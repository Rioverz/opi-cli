//! Session commands against in-process opi-hub and stub servers

mod common;

use std::process::Output;
use std::sync::Arc;

use common::hub::{
    FLASH, RAM, Requests, STUB_SESSION, TARGET, accepted, attach, capabilities, client, code,
    control_granted, gdb_block_reads, hub_with, image, listing, methods, next_tls, notification,
    one_probe, opi_at, opi_kept, pin, recording_hub, released_halted, requested, scripted_worker,
    session_answers, stderr, stdout, stub_status, tls_listener, unanswered, url_of,
};
use common::stall::unix_ms;
use common::{Running, document, example, interrupt, last_document, opi, temp_dir};
use futures_util::{SinkExt, StreamExt};
use opi_hub::HubServerTask;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

/// opi-hub with one or two probes
async fn hub(two_probes: bool) -> HubServerTask {
    let worker = if two_probes {
        example("two_probe_worker")
    } else {
        scripted_worker()
    };
    hub_with(worker, &["success"]).await
}

/// Mask per-run and per-PC members, OS user name client masked
fn normalized(value: Value) -> Value {
    match value {
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .map(|(name, member)| {
                    let member = match name.as_str() {
                        "connection_id" | "operation_id" | "generated_at_ms" | "event_seq"
                        | "since_ms" => {
                            json!(0)
                        }
                        "gdb_address" => common::hub::gdb_address(member),
                        "client_id" if member.as_str() == Some(user_name().as_str()) => {
                            json!("<user>")
                        }
                        _ => normalized(member),
                    };
                    (name, member)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(normalized).collect()),
        Value::String(text) => Value::String(common::hub::without_ids(&text)),
        other => other,
    }
}

/// User name opi-cli sends, the test user when the OS has none
fn user_name() -> String {
    common::env_user().unwrap_or_else(|| common::TEST_USER.to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_opens_a_session_that_stays_open_and_list_status_detach_see_and_close_it() {
    let hub = hub(false).await;
    let url = url_of(&hub);

    // No session open, refused naming none
    for verb in ["status", "detach"] {
        let output = opi_at(&url, &["--json", "session", verb]).await;
        assert_eq!(code(&output), Some(2), "{output:?}");
        assert_eq!(document(&output)["error"]["name"], "session_needed");
        assert!(stderr(&output).contains("no session is open"), "{output:?}");
    }
    let output = opi_at(&url, &["session", "list"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "no open sessions\n"
    );

    // Attach sole probe, session outlives opi-cli
    // Attach under reset, core halted for detach check
    let output = opi_at(
        &url,
        &[
            "--json",
            "session",
            "attach",
            "--target",
            TARGET,
            "--under-reset",
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let attached = document(&output);
    assert_eq!(
        attached["result"]["status"]["probe"]["selector"],
        "scripted-probe"
    );
    let id = attached["result"]["status"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    pin("session-attach-ok", normalized(attached));

    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let listed = document(&output);
    let sessions = listed["result"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{listed}");
    assert_eq!(sessions[0]["session_id"], id.as_str());
    assert_eq!(
        sessions[0]["controller"],
        Value::Null,
        "unowned after opi-cli exits"
    );
    pin("session-list-ok", normalized(listed));
    let output = opi_at(&url, &["session", "list"]).await;
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("SESSION"), "{text}");
    assert!(text.contains(&id) && text.contains(TARGET), "{text}");

    // Sole open session used without session flag
    let output = opi_at(&url, &["--json", "session", "status"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let status = document(&output);
    assert_eq!(status["result"]["session_id"], id.as_str());
    pin("session-status-ok", normalized(status));
    let output = opi_at(&url, &["session", "status", "--session", &id]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("controller: none"), "{text}");

    // Detach closes session, release unobserved, exit 9
    let output = opi_at(&url, &["--json", "session", "detach"]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    let uncertain = document(&output);
    assert_eq!(uncertain["error"]["name"], "target_state_uncertain");
    assert_eq!(uncertain["error"]["data"]["target_state_uncertain"], true);
    assert_eq!(uncertain["error"]["data"]["outcome"], "released_unknown");
    pin("session-detach-uncertain", normalized(uncertain));
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(document(&output)["result"]["sessions"], json!([]));

    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hubs_refusals_are_its_errors_and_name_the_session_or_controller() {
    let hub = hub(false).await;
    let url = url_of(&hub);
    let gdb = client(&url, "gdb-user").await;
    let (session, _) = gdb
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let id = session.id().to_string();

    // Probe in session, attach refused naming it
    let output = opi_at(&url, &["--json", "session", "attach", "--target", TARGET]).await;
    let refused = document(&output);
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused["error"]["code"].is_i64(), "a Hub error: {refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains(&id), "{message}");
    assert_eq!(code(&output), Some(5), "invalid_state: {output:?}");
    pin("session-attach-hub-error", normalized(refused));

    // Other client holds control, detach exits 6 naming it
    let output = opi_at(&url, &["--json", "session", "detach"]).await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "no_controller");
    assert_eq!(
        refused["error"]["data"]["controller"]["client_id"],
        "gdb-user"
    );
    assert!(
        stderr(&output).contains("controlled by gdb-user"),
        "{output:?}"
    );
    pin("session-detach-hub-error", normalized(refused));
    assert_eq!(
        session
            .status()
            .await
            .unwrap()
            .controller
            .unwrap()
            .client_id
            .as_deref(),
        Some("gdb-user"),
        "nothing was taken"
    );

    // Unknown session
    let unknown = format!("sess-{:032x}", 1);
    let output = opi_at(
        &url,
        &["--json", "session", "status", "--session", &unknown],
    )
    .await;
    assert_eq!(code(&output), Some(5), "invalid_state: {output:?}");
    let refused = document(&output);
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused["error"]["code"].is_i64(), "a Hub error: {refused}");
    pin("session-status-hub-error", normalized(refused));

    // Watch checks snapshot first, unknown session exits 2
    let output = opi_at(&url, &["--json", "session", "watch", "--session", &unknown]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "unknown_session");
    assert!(
        refused["error"]["message"].as_str().unwrap().contains(&id),
        "it lists the open one: {refused}"
    );

    gdb.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_two_probes_opi_does_not_guess_and_with_two_sessions_needs_one_named() {
    let hub = hub(true).await;
    let url = url_of(&hub);

    // Two probes and no probe flag, both listed and nothing attached
    let output = opi_at(&url, &["--json", "session", "attach", "--target", TARGET]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "probe_needed");
    let text = stderr(&output);
    assert!(
        text.contains("scripted-probe (serial SCRIPTED)")
            && text.contains("scripted-probe-2 (serial OTHER)"),
        "{text}"
    );
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(document(&output)["result"]["sessions"], json!([]));

    // Probe matching none listed
    let output = opi_at(&url, &["--json", "session", "attach", "--probe", "nope"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "unknown_probe");

    // Pick probe by serial or selector
    let second = attach(&url, &["--probe", "OTHER"]).await;
    let first = attach(&url, &["--probe", "scripted-probe"]).await;
    for (id, selector) in [(&second, "scripted-probe-2"), (&first, "scripted-probe")] {
        let output = opi_at(&url, &["--json", "session", "status", "--session", id]).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        assert_eq!(document(&output)["result"]["probe"]["selector"], selector);
    }

    // Two sessions and no session flag, exit 2 naming both
    for verb in ["status", "detach"] {
        let output = opi_at(&url, &["--json", "session", verb]).await;
        assert_eq!(code(&output), Some(2), "{output:?}");
        assert_eq!(document(&output)["error"]["name"], "session_needed");
        let text = stderr(&output);
        assert!(text.contains(&first) && text.contains(&second), "{text}");
    }
    for id in [&first, &second] {
        // Close session, scripted target state uncertain
        let output = opi_at(&url, &["session", "detach", "--session", id]).await;
        assert_eq!(code(&output), Some(9), "{output:?}");
    }
    hub.shutdown().await;
}

/// Serial in remembered probe file
fn remembered_serial(data: &std::path::Path) -> Value {
    let file = std::fs::read(data.join("opi-cli.json")).unwrap();
    serde_json::from_slice::<Value>(&file).unwrap()["probe"]["serial"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_named_once_is_remembered_across_a_hub_restart_and_named_not_guessed_by_scripts() {
    let data = temp_dir();
    let hub_one = hub(true).await;
    let url = url_of(&hub_one);
    let words = [
        "--json", "session", "attach", "--target", TARGET, "--probe", "OTHER",
    ];
    let output = opi_kept(&url, data.path(), &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let id = document(&output)["result"]["status"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Close session, scripted target state uncertain
    let output = opi_kept(&url, data.path(), &["session", "detach", "--session", &id]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    hub_one.shutdown().await;
    assert_eq!(remembered_serial(data.path()), "OTHER");

    let hub_two = hub(true).await;
    let url = url_of(&hub_two);
    // No terminal, two probes and no probe flag
    let attach = ["--json", "session", "attach", "--target", TARGET];
    let output = opi_kept(&url, data.path(), &attach).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "probe_needed");
    assert!(
        stderr(&output).contains(
            "opi: note: the remembered probe is scripted-probe-2; --probe remembered uses it\n"
        ),
        "{output:?}"
    );

    let mut words = attach.to_vec();
    words.extend(["--probe", "remembered"]);
    let output = opi_kept(&url, data.path(), &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let attached = document(&output);
    assert_eq!(
        attached["result"]["status"]["probe"]["selector"],
        "scripted-probe-2"
    );
    assert!(
        stderr(&output).contains(
            "opi: note: using the remembered probe scripted-probe-2 (serial OTHER); --probe picks another\n"
        ),
        "{output:?}"
    );
    assert_eq!(remembered_serial(data.path()), "OTHER");
    let id = attached["result"]["status"]["session_id"].as_str().unwrap();
    let output = opi_kept(&url, data.path(), &["session", "detach", "--session", id]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");

    // Second probe flag replaces it
    let mut words = attach.to_vec();
    words.extend(["--probe", "scripted-probe"]);
    let output = opi_kept(&url, data.path(), &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(remembered_serial(data.path()), "SCRIPTED");
    let output = opi_kept(&url, data.path(), &attach).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert!(
        stderr(&output).contains("the remembered probe is scripted-probe;"),
        "{output:?}"
    );
    hub_two.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_resolve_remembers_its_probe_across_a_hub_restart_too() {
    let data = temp_dir();
    let hub_one = hub(true).await;
    let url = url_of(&hub_one);
    let words = ["target", "resolve", "--probe", "SCRIPTED"];
    let output = opi_kept(&url, data.path(), &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    hub_one.shutdown().await;
    assert_eq!(remembered_serial(data.path()), "SCRIPTED");

    let hub_two = hub(true).await;
    let url = url_of(&hub_two);
    let output = opi_kept(&url, data.path(), &["--json", "target", "resolve"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "probe_needed");
    assert!(
        stderr(&output).contains(
            "opi: note: the remembered probe is scripted-probe; --probe remembered uses it\n"
        ),
        "{output:?}"
    );
    let words = ["target", "resolve", "--probe", "remembered"];
    let output = opi_kept(&url, data.path(), &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(
        text.starts_with(&format!("scripted-probe: {TARGET} over ")),
        "{text}"
    );
    hub_two.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_remembered_probe_file_is_a_warning_and_the_pick_goes_on() {
    let data = temp_dir();
    let file = data.path().join("opi-cli.json");
    std::fs::write(&file, "not json").unwrap();
    let warning = format!(
        "opi: warning: cannot read the remembered probe from {}: ",
        file.display()
    );
    let hub = hub(true).await;
    let url = url_of(&hub);
    let attach = ["--json", "session", "attach", "--target", TARGET];
    let output = opi_kept(&url, data.path(), &attach).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "probe_needed");
    assert!(stderr(&output).contains(&warning), "{output:?}");
    assert!(
        stderr(&output).contains("; going on without it\n"),
        "{output:?}"
    );

    let mut words = attach.to_vec();
    words.extend(["--probe", "remembered"]);
    let output = opi_kept(&url, data.path(), &words).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "unknown_probe");
    assert!(stderr(&output).contains(&warning), "{output:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "not json");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hub_exits_3_for_every_session_command() {
    for (verb, fixture, name) in [
        (
            "attach",
            Some("session-attach-no-hub"),
            "hub_program_not_found",
        ),
        ("list", Some("session-list-no-hub"), "hub_not_running"),
        ("status", Some("session-status-no-hub"), "hub_not_running"),
        ("detach", Some("session-detach-no-hub"), "hub_not_running"),
        // Watch never starts a hub
        ("watch", None, "hub_not_running"),
    ] {
        let output = tokio::task::spawn_blocking(move || opi(&["--json", "session", verb], &[]))
            .await
            .unwrap();
        assert_eq!(code(&output), Some(3), "{output:?}");
        let error = document(&output);
        assert_eq!(error["error"]["name"], name);
        if let Some(fixture) = fixture {
            pin(fixture, normalized(error));
        }
    }
}

/// Stub server failing session list and sending unknown event
async fn stub_server() -> String {
    stub_server_sending(vec![
        json!({"jsonrpc": "2.0", "method": "session.from_mars",
        "params": {"event_seq": 8, "colour": "red"}}),
    ])
    .await
}

/// Each event as a text frame, send errors ignored
async fn send_events<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    events: &[Value],
) {
    for event in events {
        socket.send(Message::text(event.to_string())).await.ok();
    }
}

/// Stub failing session list, sending these events, then closing
async fn stub_server_sending(after: Vec<Value>) -> String {
    let after = Arc::new(after);
    let (listener, url) = tls_listener().await;
    tokio::spawn(async move {
        loop {
            let stream = next_tls(&listener).await;
            let after = Arc::clone(&after);
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let (reply, then) = match request["method"].as_str() {
                        Some("hub.negotiate") => (
                            json!({"jsonrpc": "2.0", "id": request["id"], "result": accepted()}),
                            None,
                        ),
                        Some("session.subscribe") => (
                            json!({"jsonrpc": "2.0", "id": request["id"], "result": {
                                "generated_at_ms": 1, "sessions": [], "event_seq": 7}}),
                            Some(&after),
                        ),
                        _ => (
                            json!({"jsonrpc": "2.0", "id": request["id"], "error": {
                                "code": -32603, "message": "the sessions cannot be read",
                                "data": {"code": "internal_error", "action": "stop",
                                "target_state_uncertain": false}}}),
                            None,
                        ),
                    };
                    if socket.send(Message::text(reply.to_string())).await.is_err() {
                        break;
                    }
                    if let Some(events) = then {
                        send_events(&mut socket, events).await;
                        socket.close(None).await.ok();
                        break;
                    }
                }
            });
        }
    });
    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_error_on_session_list_exits_with_its_code_mapping() {
    let url = stub_server().await;
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(code(&output), Some(1), "{output:?}");
    pin("session-list-hub-error", normalized(document(&output)));
}

/// Stub server with given detach result, scripted one never succeeds
async fn detach_server(detach: Value) -> String {
    let (listener, url) = tls_listener().await;
    let status = stub_status("halted", &Value::Null);
    tokio::spawn(async move {
        loop {
            let stream = next_tls(&listener).await;
            let (status, detach) = (status.clone(), detach.clone());
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let result = match request["method"].as_str() {
                        Some("hub.negotiate") => accepted(),
                        Some("session.list") => json!({"sessions": [status]}),
                        Some("session.acquire_control") => control_granted(),
                        Some("session.detach") => detach.clone(),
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
    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detach_whose_target_state_is_known_exits_0_and_prints_its_outcome() {
    let url = detach_server(released_halted()).await;
    let output = opi_at(&url, &["--json", "session", "detach"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let detached = document(&output);
    assert_eq!(detached["ok"], true);
    assert_eq!(detached["result"]["outcome"], "released_halted");
    assert_eq!(detached["result"]["target_state_uncertain"], false);
    pin("session-detach-ok", normalized(detached));
    let output = opi_at(&url, &["session", "detach"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("detached session {STUB_SESSION}: released_halted\n")
    );
}

/// Unreadable detach result is bad result, by opi-client accessor
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detach_result_that_does_not_read_is_bad_result_and_exits_3() {
    let url = detach_server(json!({"ok": true, "outcome": 7})).await;
    let output = opi_at(&url, &["--json", "session", "detach"]).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "bad_result", "{error}");
    assert_eq!(error["error"]["code"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_prints_the_snapshot_then_another_clients_changes_in_order_and_ends_when_the_session_closes()
 {
    let hub = hub(false).await;
    let url = url_of(&hub);
    let gdb = client(&url, "gdb-user").await;
    let (session, _) = gdb
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let id = session.id().to_string();

    let mut watch = Running::interruptible(&url, &["--json", "session", "watch", "--session", &id]);
    let snapshot = watch.json_line();
    let sessions = snapshot["snapshot"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{snapshot}");
    assert_eq!(sessions[0]["status"]["session_id"], id.as_str());

    // Second client changes in opi-hub order
    session.run().await.unwrap();
    session.halt(None).await.unwrap();
    let mut states = Vec::new();
    let mut last_seq = 0;
    while states.len() < 2 {
        let line = watch.json_line();
        assert_eq!(line["params"]["session_id"], id.as_str(), "{line}");
        let seq = line["params"]["event_seq"].as_u64().unwrap();
        assert!(seq > last_seq, "in order: {line}");
        last_seq = seq;
        if line["method"] == "session.state_changed" {
            states.push(line["params"]["status"]["run_state"].clone());
        }
    }
    assert_eq!(states, [json!("running"), json!("halted")]);

    // Watch ends on session close, final document last
    session.detach().await.unwrap();
    let last = loop {
        let line = watch.json_line();
        if line.get("schema").is_some() {
            break line;
        }
    };
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["result"]["ended"], "session_closed");
    assert_eq!(watch.exit().await, Some(0));

    gdb.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_ends_cleanly_on_ctrl_c() {
    let hub = hub(false).await;
    let url = url_of(&hub);
    let mut watch = Running::interruptible(&url, &["--json", "session", "watch"]);
    let snapshot = watch.json_line();
    assert_eq!(snapshot["snapshot"]["sessions"], json!([]));
    watch.interrupt();
    let last = watch.json_line();
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["result"], json!({"ended": "interrupted", "events": 0}));
    assert_eq!(watch.exit().await, Some(0));
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_passes_an_unknown_event_kind_through_unchanged() {
    let url = stub_server().await;
    let mut watch = Running::interruptible(&url, &["--json", "session", "watch"]);
    assert_eq!(watch.json_line()["snapshot"]["event_seq"], 7);
    assert_eq!(
        watch.json_line(),
        json!({"method": "session.from_mars", "params": {"event_seq": 8, "colour": "red"}})
    );
    // Stub closes connection, final document says so
    let last = watch.json_line();
    assert_eq!(last["ok"], false, "{last}");
    assert_eq!(last["error"]["name"], "connection_closed");
    assert_eq!(watch.exit().await, Some(3));
}

/// opi-hub refusal of a wire, as an identify read failure
const WIRE_REFUSAL: &str = "the target did not answer on jtag";

/// Stub answers: one probe, attach fails `read_failed`
///
/// The session read after the refusal gets method not found
fn refused_attach() -> Vec<(&'static str, Value)> {
    let refusal = json!({"error": {"code": -32015, "message": WIRE_REFUSAL,
        "data": {"code": "read_failed", "action": "stop", "target_state_uncertain": false}}});
    vec![("probe.list", one_probe()), ("session.attach", refusal)]
}

/// opi-hub's own detection text, which ends in a full stop
const DETECTION_FAILED: &str = "Target auto-detection failed.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_message_ending_in_a_full_stop_takes_the_hint_with_no_doubled_stop() {
    let refusal = json!({"error": {"code": -32015, "message": DETECTION_FAILED,
        "data": {"code": "not_detected", "action": "stop", "target_state_uncertain": false}}});
    let (url, _seen) = recording_hub(
        true,
        vec![("probe.list", one_probe()), ("session.attach", refusal)],
    )
    .await;
    let output = opi_at(&url, &["--json", "session", "attach"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let message = document(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        message
            .starts_with("Target auto-detection failed; if the chip's identity could not be read"),
        "{message}"
    );
    assert!(!message.contains(".;"), "{message}");
    assert!(message.contains("`opi target search <part>`"), "{message}");
    assert!(message.contains("--target NAME"), "{message}");

    let output = opi_at(&url, &["session", "attach"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let text = stderr(&output);
    assert!(text.contains("Target auto-detection failed; if"), "{text}");
    assert!(!text.contains(".;"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_sends_the_named_transport_and_null_without_the_option() {
    for (extra, sent) in [
        (&[][..], Value::Null),
        (&["--transport", "swd"][..], json!("swd")),
        (&["--transport", "jtag"][..], json!("jtag")),
        (&["--transport", "cjtag"][..], json!("cjtag")),
        (&["--transport", "cjtag_short"][..], json!("cjtag_short")),
    ] {
        let (url, seen) = recording_hub(true, refused_attach()).await;
        let mut words = vec!["--json", "session", "attach"];
        words.extend(extra);
        opi_at(&url, &words).await;
        let requests = seen.lock().unwrap().clone();
        let attach = requests
            .iter()
            .find(|request| request["method"] == "session.attach")
            .unwrap_or_else(|| panic!("{extra:?}: no session.attach in {requests:?}"));
        let params = attach["params"].as_object().unwrap();
        assert!(params.contains_key("transport"), "{extra:?}: {attach}");
        assert_eq!(params["transport"], sent, "{extra:?}: {attach}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_with_jtag_reports_the_jtag_session_the_hub_opened() {
    let hub = hub(false).await;
    let url = url_of(&hub);
    let output = opi_at(
        &url,
        &["--json", "session", "attach", "--transport", "jtag"],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let attached = document(&output);
    assert_eq!(
        attached["result"]["status"]["target"]["transport"], "jtag",
        "{attached}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_text_names_the_wire_the_session_runs_on() {
    for (extra, line) in [
        (&[][..], "transport: swd"),
        (&["--transport", "jtag"][..], "transport: jtag"),
    ] {
        let hub = hub(false).await;
        let mut words = vec!["session", "attach"];
        words.extend(extra);
        let output = opi_at(&url_of(&hub), &words).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let out = stdout(&output);
        let wires: Vec<&str> = out
            .lines()
            .filter(|line| line.starts_with("transport"))
            .collect();
        assert_eq!(wires, [line], "{out}");
        hub.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transport_that_is_not_a_wire_name_is_a_usage_error_and_reaches_no_hub() {
    for value in ["SWD", "auto", "cjtag-short"] {
        let (url, seen) = recording_hub(true, refused_attach()).await;
        let output = opi_at(&url, &["session", "attach", "--transport", value]).await;
        assert_eq!(code(&output), Some(2), "{value}: {output:?}");
        let stderr = stderr(&output);
        assert!(
            stderr.contains(&format!("invalid value '{value}' for '--transport"))
                && stderr.contains("opi session attach --help shows the usage"),
            "{value}: {stderr}"
        );
        assert!(methods(&seen).is_empty(), "{value}: {:?}", methods(&seen));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wire_the_hub_refuses_is_its_error_exits_4_and_opens_no_session() {
    let (url, seen) = recording_hub(true, refused_attach()).await;
    let output = opi_at(
        &url,
        &["--json", "session", "attach", "--transport", "jtag"],
    )
    .await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["code"], -32015, "{error}");
    assert_eq!(error["error"]["name"], "detection_failed", "{error}");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains(WIRE_REFUSAL), "{message}");
    // Hint kept with a transport named
    assert!(message.contains("--target NAME"), "{message}");
    // Only the session read follows, nothing opens a session
    assert_eq!(
        methods(&seen),
        [
            "hub.negotiate",
            "probe.list",
            "session.attach",
            "session.list"
        ],
    );

    let output = opi_at(&url, &["session", "attach", "--transport", "jtag"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    assert!(stderr(&output).contains(WIRE_REFUSAL), "{output:?}");
}

/// The clock the speed tests ask for
const ASKED_KHZ: u32 = 4000;
/// One past the contract's top clock
const ONE_PAST_TOP_KHZ: u32 = u32::MAX / 1_000 + 1;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_with_a_speed_reports_the_clock_the_session_holds() {
    let speed = ASKED_KHZ.to_string();
    let json_hub = hub(false).await;
    let output = opi_at(
        &url_of(&json_hub),
        &[
            "--json", "session", "attach", "--target", TARGET, "--speed", &speed,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let attached = document(&output);
    assert_eq!(
        attached["result"]["status"]["speed_khz"], ASKED_KHZ,
        "{attached}"
    );
    json_hub.shutdown().await;

    let text_hub = hub(false).await;
    let output = opi_at(
        &url_of(&text_hub),
        &["session", "attach", "--target", TARGET, "--speed", &speed],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.lines().any(|line| line == "probe clock: 4000 kHz"),
        "{text}"
    );
    text_hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_without_a_speed_has_no_clock_member_or_line() {
    let json_hub = hub(false).await;
    let output = opi_at(
        &url_of(&json_hub),
        &["--json", "session", "attach", "--target", TARGET],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let attached = document(&output);
    let status = &attached["result"]["status"];
    assert!(status.get("speed_khz").is_none(), "{status}");
    json_hub.shutdown().await;

    let text_hub = hub(false).await;
    let output = opi_at(
        &url_of(&text_hub),
        &["session", "attach", "--target", TARGET],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("probe clock"), "{text}");
    text_hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_speed_the_hub_refuses_exits_2_and_opens_no_session() {
    let hub = hub(false).await;
    let url = url_of(&hub);
    for speed in [0, ONE_PAST_TOP_KHZ] {
        let speed = speed.to_string();
        let output = opi_at(
            &url,
            &[
                "--json", "session", "attach", "--target", TARGET, "--speed", &speed,
            ],
        )
        .await;
        assert_eq!(code(&output), Some(2), "{speed}: {output:?}");
        let error = document(&output);
        assert_eq!(error["error"]["name"], "invalid_params", "{speed}: {error}");
        let output = opi_at(&url, &["--json", "session", "list"]).await;
        assert_eq!(
            document(&output)["result"]["sessions"],
            json!([]),
            "{speed}"
        );
    }

    let output = opi_at(&url, &["session", "attach", "--speed", "abc"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert!(
        stderr(&output).contains("invalid value 'abc' for '--speed"),
        "{output:?}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_speed_the_probe_refuses_exits_4_with_no_target_hint_and_opens_no_session() {
    let hub = hub_with(scripted_worker(), &["refuses-speed"]).await;
    let url = url_of(&hub);
    let speed = ASKED_KHZ.to_string();
    let output = opi_at(&url, &["--json", "session", "attach", "--speed", &speed]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["code"], -32015, "{error}");
    assert_eq!(error["error"]["name"], "detection_failed", "{error}");
    assert_eq!(
        error["error"]["data"]["code"], "unsupported_speed",
        "{error}"
    );
    let message = error["error"]["message"].as_str().unwrap();
    assert!(!message.contains("--target NAME"), "{message}");
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(document(&output)["result"]["sessions"], json!([]));

    let output = opi_at(&url, &["session", "attach", "--speed", &speed]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let text = stderr(&output);
    assert!(text.contains("opi: error:"), "{text}");
    assert!(!text.contains("--target NAME"), "{text}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cjtag_form_the_probe_cannot_drive_shows_the_refusal_with_no_target_hint() {
    // The scripted probe is CMSIS-DAP, which cannot drive either cJTAG form
    let hub = hub(false).await;
    let url = url_of(&hub);
    for (wire, form) in [("cjtag", "cJTAG"), ("cjtag_short", "cJTAG (Short OAC)")] {
        let refusal = format!("The probe does not support the {form} protocol.");
        let words = ["--json", "session", "attach", "--transport", wire];
        let output = opi_at(&url, &words).await;
        assert_eq!(code(&output), Some(4), "{wire}: {output:?}");
        let error = document(&output);
        assert_eq!(error["error"]["code"], -32015, "{error}");
        assert_eq!(
            error["error"]["data"]["code"], "transport_select_failed",
            "{error}"
        );
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains(&refusal), "{message}");
        assert!(!message.contains("--target NAME"), "{message}");

        let output = opi_at(&url, &words[1..]).await;
        assert_eq!(code(&output), Some(4), "{wire}: {output:?}");
        let text = stderr(&output);
        assert!(text.contains("opi: error:"), "{text}");
        assert!(text.contains(&refusal), "{text}");
        assert!(!text.contains("--target NAME"), "{text}");
    }
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(document(&output)["result"]["sessions"], json!([]));
    hub.shutdown().await;
}

/// Unforced stop by connection 3, closing the stub session
fn stop_params() -> Value {
    json!({"stop": {"forced": false,
                    "caller": {"kind": "connection", "connection_id": 3, "client_id": "cli"},
                    "authority": "operator"},
           "sessions": [STUB_SESSION]})
}

/// `HubStopCause` text of `stop_params`
const STOP_CAUSE: &str = "forced=false by connection 3 (cli) authority=operator";

/// Stub hub that stops at `cut`: answers the calls before it, then
/// sends the notice with `stop`, the `after` events, closes (1001)
///
/// A cut on subscribe answers it first, so a watch sees the notice
async fn stopping_server(cut: &'static str, stop: Value, after: Vec<Value>) -> String {
    let (listener, url) = tls_listener().await;
    tokio::spawn(async move {
        loop {
            let stream = next_tls(&listener).await;
            let (stop, after) = (stop.clone(), after.clone());
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let method = request["method"].as_str().unwrap_or_default();
                    let result = match method {
                        "hub.negotiate" => accepted(),
                        "session.list" => {
                            json!({"sessions": [stub_status("halted", &Value::Null)]})
                        }
                        "session.acquire_control" => control_granted(),
                        "session.subscribe" => json!({"generated_at_ms": 1, "event_seq": 7,
                            "sessions": [{"status": stub_status("halted", &Value::Null),
                                "capabilities": capabilities()}]}),
                        _ => Value::Null,
                    };
                    if method != cut || cut == "session.subscribe" {
                        let reply =
                            json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                        if socket.send(Message::text(reply.to_string())).await.is_err() {
                            break;
                        }
                    }
                    if method == cut {
                        let notice =
                            json!({"jsonrpc": "2.0", "method": "hub.stopping", "params": stop});
                        socket.send(Message::text(notice.to_string())).await.ok();
                        send_events(&mut socket, &after).await;
                        common::hub::close_stopping(socket).await;
                        break;
                    }
                }
            });
        }
    });
    url
}

/// Stub session detached, as a stopping hub closes a session
fn detached_event() -> Value {
    json!({"jsonrpc": "2.0", "method": "session.state_changed", "params": {
        "event_seq": 8, "session_id": STUB_SESSION, "status": stub_status("detached", &Value::Null),
        "time_ms": 1_008}})
}

/// Session that is not the watched one
const OTHER_SESSION: &str = "sess-00000000000000000000000000000002";

/// Detach of another session, sent after the notice
fn other_session_event() -> Value {
    let mut event = detached_event();
    event["params"]["session_id"] = json!(OTHER_SESSION);
    event
}

/// Milliseconds in one day
const DAY_MS: u64 = 86_400_000;
/// Clock window slack at each end, for a small wall-clock step
const CLOCK_SLACK_MS: u64 = 2_000;

/// Valid `HH:MM:SS.mmm` as milliseconds of the day
fn day_ms(time: &str) -> u64 {
    let field = |from: usize, to: usize| time[from..to].parse::<u64>().unwrap();
    ((field(0, 2) * 60 + field(3, 5)) * 60 + field(6, 8)) * 1000 + field(9, 12)
}

/// Time of day between two clock reads, with slack and midnight wrap
fn in_window(shown: u64, before: u64, after: u64) -> bool {
    let start = before.saturating_sub(CLOCK_SLACK_MS);
    let Some(span) = (after + CLOCK_SLACK_MS).checked_sub(start) else {
        return false;
    };
    (shown + DAY_MS - start % DAY_MS) % DAY_MS <= span
}

/// Valid `HH:MM:SS.mmm`
fn is_clock(text: &str) -> bool {
    let bytes = text.as_bytes();
    let field = |at: usize, max: u8| {
        bytes[at].is_ascii_digit()
            && bytes[at + 1].is_ascii_digit()
            && (bytes[at] - b'0') * 10 + (bytes[at + 1] - b'0') <= max
    };
    bytes.len() == 12
        && field(0, 23)
        && bytes[2] == b':'
        && field(3, 59)
        && bytes[5] == b':'
        && field(6, 59)
        && bytes[8] == b'.'
        && bytes[9..].iter().all(u8::is_ascii_digit)
}

/// Stop line with its clock cut out, after checking the clock
fn without_clock(line: &str, before: u64, after: u64) -> String {
    let at = line.find(" hub stopping: ").expect(line);
    let (head, tail) = line.split_at(at);
    let (head, time) = head.split_at(head.len().saturating_sub(12));
    assert!(
        head.ends_with("-- ") && is_clock(time),
        "clock field {time:?} in {line:?}"
    );
    assert!(
        in_window(day_ms(time), before, after),
        "time {time} not in window {before}..{after} ms (slack {CLOCK_SLACK_MS} ms) in {line:?}"
    );
    format!("{head}<time>{tail}")
}

#[test]
fn the_clock_check_takes_only_a_valid_time() {
    assert!(is_clock("16:00:12.345"));
    assert!(is_clock("23:59:59.999"));
    for bad in [
        "24:00:00.000",
        "16:60:12.345",
        "16:00:12,345",
        "16:00:12.34",
        "--:--:--.---",
    ] {
        assert!(!is_clock(bad), "{bad}");
    }
    assert_eq!(day_ms("23:59:59.999"), DAY_MS - 1);
    let ten = day_ms("10:00:00.000");
    assert!(in_window(day_ms("10:00:01.000"), ten, ten + 5_000));
    assert!(!in_window(day_ms("11:00:00.000"), ten, ten + 5_000));
    // Clock stepped back past the slack between the reads
    assert!(!in_window(ten, ten + 10_000, ten));
    // Before read late on one day, after read early on the next
    let late = DAY_MS - 1_000;
    assert!(in_window(day_ms("23:59:59.500"), late, late + 2_000));
    assert!(in_window(day_ms("00:00:00.500"), late, late + 2_000));
    assert!(!in_window(day_ms("12:00:00.000"), late, late + 2_000));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_prints_the_stop_line_and_ends_hub_stopped_with_the_cause() {
    let url = stopping_server("session.subscribe", stop_params(), Vec::new()).await;
    let before = unix_ms();
    let output = opi_at(&url, &["session", "watch"]).await;
    let after = unix_ms();
    assert_eq!(code(&output), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let stops: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("hub stopping"))
        .collect();
    assert_eq!(stops.len(), 1, "{output:?}");
    // No --session: the column for an event with no session
    assert_eq!(
        without_clock(stops[0], before, after),
        format!("-------- -- <time> hub stopping: {STOP_CAUSE}; closes 1 session(s)")
    );
    assert!(
        stderr(&output).contains(&format!("opi-hub stopped: {STOP_CAUSE}")),
        "{output:?}"
    );
    assert_eq!(
        stderr(&output).matches("opi-hub stopped: ").count(),
        1,
        "{output:?}"
    );

    let output = opi_at(&url, &["--json", "session", "watch"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        lines.contains(&json!({"method": "hub.stopping", "params": stop_params()})),
        "{output:?}"
    );
    let last = lines.last().unwrap();
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["result"]["ended"], "hub_stopped", "{last}");
    assert_eq!(last["result"]["cause"], STOP_CAUSE, "{last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_of_a_session_ends_hub_stopped_unless_its_detach_comes_after_the_notice() {
    // No detach after the notice: the stop ends it
    let url = stopping_server("session.subscribe", stop_params(), Vec::new()).await;
    let before = unix_ms();
    let output = opi_at(&url, &["session", "watch", "--session", STUB_SESSION]).await;
    let after = unix_ms();
    assert_eq!(code(&output), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let stops: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("hub stopping"))
        .collect();
    assert_eq!(stops.len(), 1, "{output:?}");
    // With --session: no session column
    assert_eq!(
        without_clock(stops[0], before, after),
        format!("-- <time> hub stopping: {STOP_CAUSE}; closes 1 session(s)")
    );
    assert!(
        stderr(&output).contains(&format!("opi-hub stopped: {STOP_CAUSE}")),
        "{output:?}"
    );
    // Then a detach of another session after the notice, hidden
    let other = stopping_server(
        "session.subscribe",
        stop_params(),
        vec![other_session_event()],
    )
    .await;
    for url in [&url, &other] {
        let output = opi_at(
            url,
            &["--json", "session", "watch", "--session", STUB_SESSION],
        )
        .await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let last = last_document(&output);
        assert_eq!(last["result"]["ended"], "hub_stopped", "{last}");
        assert!(
            !common::hub::stdout(&output).contains(OTHER_SESSION),
            "{output:?}"
        );
    }

    // Its detach after the notice: the watch ends session_closed first
    let url = stopping_server("session.subscribe", stop_params(), vec![detached_event()]).await;
    let output = opi_at(&url, &["session", "watch", "--session", STUB_SESSION]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.contains("hub stopping"))
            .count(),
        1,
        "{output:?}"
    );
    let output = opi_at(
        &url,
        &["--json", "session", "watch", "--session", STUB_SESSION],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let last = last_document(&output);
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["result"]["ended"], "session_closed", "{last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_notice_whose_cause_does_not_read_prints_it_as_sent_and_the_count_as_a_question_mark()
 {
    let stop = json!({"stop": {"forced": "maybe", "by": "moon"}, "sessions": "all"});
    let url = stopping_server("session.subscribe", stop, Vec::new()).await;
    let before = unix_ms();
    let output = opi_at(&url, &["session", "watch"]).await;
    let after = unix_ms();
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let stops: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("hub stopping"))
        .collect();
    assert_eq!(stops.len(), 1, "{output:?}");
    assert_eq!(
        without_clock(stops[0], before, after),
        r#"-------- -- <time> hub stopping: {"by":"moon","forced":"maybe"}; closes ? session(s)"#
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_whose_resubscribe_fails_prints_its_open_fold_before_the_failure() {
    // Two GDB reads leave a fold open, close comes inside the quiet gap
    let events = gdb_block_reads(2)
        .iter()
        .map(|(method, params)| notification(method, params))
        .collect();
    let url = stub_server_sending(events).await;
    let output = opi_at(&url, &["session", "watch"]).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = stderr(&output);
    let message = error
        .lines()
        .find_map(|line| line.strip_prefix("opi: error: "))
        .unwrap_or_else(|| panic!("no error line: {error}"));
    assert!(message.starts_with("the watch stopped after"), "{error}");
    assert!(message.ends_with("the connection is closed"), "{error}");
    // Fold then its result line end stdout
    let stdout = common::hub::stdout(&output);
    let lines: Vec<&str> = stdout.lines().collect();
    let [.., fold, result] = lines[..] else {
        panic!("fewer than two lines: {stdout}");
    };
    assert!(
        fold.contains(" gdb read ") && fold.contains("(2 reads)"),
        "{stdout}"
    );
    assert!(result.contains(" hub ok "), "{stdout}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_whose_stream_ends_with_no_stop_still_ends_connection_closed() {
    // stub_server closes after one unknown event, no notice
    let url = stub_server().await;
    let output = opi_at(&url, &["--json", "session", "watch"]).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let last = last_document(&output);
    assert_eq!(last["error"]["name"], "connection_closed", "{last}");
    let message = last["error"]["message"].as_str().unwrap();
    assert!(message.contains("after 1 event(s)"), "{last}");
    assert!(message.ends_with("the connection is closed"), "{last}");
    assert!(
        !String::from_utf8(output.stdout.clone())
            .unwrap()
            .contains("hub.stopping")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_call_cut_by_a_stop_exits_3_hub_stopped_and_a_changing_one_9_outcome_unknown() {
    let url = stopping_server("session.list", stop_params(), Vec::new()).await;
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "hub_stopped", "{error}");
    assert_eq!(
        error["error"]["message"],
        format!("opi-hub stopped: {STOP_CAUSE}")
    );

    let url = stopping_server("session.detach", stop_params(), Vec::new()).await;
    let output = opi_at(&url, &["--json", "session", "detach"]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "outcome_unknown", "{error}");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("opi-hub stopped: {STOP_CAUSE}")),
        "{error}"
    );
}

/// Run picked the stub session: first request after the list names it
fn assert_picked_stub(output: &Output, requests: &Requests, from: usize) {
    assert_ne!(
        document(output)["error"]["name"],
        "session_needed",
        "{output:?}"
    );
    let log = requests.lock().unwrap();
    let picked = log[from..]
        .iter()
        .skip_while(|request| request["method"] != "session.list")
        .skip(1)
        .find_map(|request| request["params"]["session_id"].as_str());
    assert_eq!(picked, Some(STUB_SESSION), "{output:?}");
}

/// Message of a run that exits 2 with the named error
fn refused_with(output: &Output, name: &str) -> String {
    assert_eq!(code(output), Some(2), "{output:?}");
    let error = &document(output)["error"];
    assert_eq!(error["name"], name, "{error}");
    error["message"].as_str().unwrap().to_owned()
}

/// Other session, detached
fn detached_other() -> Value {
    let mut status = stub_status("detached", &json!("probe_lost"));
    status["session_id"] = json!(OTHER_SESSION);
    status
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_session_flag_a_target_command_skips_a_detached_session_and_status_counts_it() {
    let statuses = [stub_status("halted", &Value::Null), detached_other()];
    let (url, requests) = recording_hub(true, listing(&statuses)).await;

    let output = opi_at(&url, &["--json", "mem", "read", RAM, "4"]).await;
    assert_picked_stub(&output, &requests, 0);

    let output = opi_at(&url, &["--json", "session", "status"]).await;
    let message = refused_with(&output, "session_needed");
    assert!(message.starts_with("2 sessions are open"), "{message}");
    assert!(
        message.contains(STUB_SESSION) && message.contains(OTHER_SESSION),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_session_flag_session_commands_use_a_lone_detached_session() {
    let statuses = [stub_status("detached", &json!("probe_lost"))];
    let (url, requests) = recording_hub(true, listing(&statuses)).await;

    for words in [
        &["--json", "session", "status"][..],
        &["--json", "session", "capabilities"],
        &["--json", "session", "detach"],
        &["--json", "debug", "stop-reason"],
        &["--json", "control", "force", "--reason", "r", "--yes"],
    ] {
        let from = requests.lock().unwrap().len();
        let output = opi_at(&url, words).await;
        assert_picked_stub(&output, &requests, from);
    }

    let output = opi_at(&url, &["--json", "mem", "read", RAM, "4"]).await;
    let message = refused_with(&output, "session_needed");
    assert!(
        message.starts_with("no usable session: 1 detached"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blank_hub_flag_is_a_usage_error_before_any_hub_is_reached() {
    let (url, requests) = recording_hub(true, Vec::new()).await;
    let usage = |output: &Output| {
        let message = refused_with(output, "usage");
        assert!(message.contains("--hub"), "{message}");
    };

    // OPI_HUB_URL answers, a blank flag still never reaches it
    for words in [
        &["--hub", " ", "--json", "probe", "list"][..],
        &["--hub=", "--json", "probe", "list"],
    ] {
        let hub = url.clone();
        let output = tokio::task::spawn_blocking(move || opi(words, &[("OPI_HUB_URL", &hub)]))
            .await
            .unwrap();
        usage(&output);
    }
    assert_eq!(methods(&requests), Vec::<String>::new());

    // No OPI_HUB_URL: nothing started in the data folder
    let data = temp_dir();
    usage(&opi_kept(" ", data.path(), &["--json", "probe", "list"]).await);
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);

    // A command that returns inside the start match is refused too
    usage(&opi_at(" ", &["--json", "commands"]).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_with_no_session_flag_on_another_clients_session_stops_and_attaches_nothing() {
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/debug-halt-hub-error.json")).unwrap();
    let refusal = &recorded["error"]["data"];
    let owner = &refusal["controller"];
    let mut answers = session_answers();
    for (method, answer) in &mut answers {
        match *method {
            "session.list" => answer["result"]["sessions"][0]["controller"] = owner.clone(),
            "session.status" => answer["result"]["controller"] = owner.clone(),
            "session.acquire_control" => {
                *answer = json!({"error": {"code": -32011,
                    "message": "session already has a controller", "data": refusal}});
            }
            _ => {}
        }
    }
    // A second probe is free, which nothing may look for
    let mut probes = one_probe();
    let mut in_use = probes["result"]["probes"][0].clone();
    in_use["selector"] = json!("probe-in-session");
    in_use["session_id"] = json!("sess-00000000000000000000000000000007");
    probes["result"]["probes"]
        .as_array_mut()
        .unwrap()
        .insert(0, in_use);
    answers.push(("probe.list", probes));
    let (url, requests) = recording_hub(true, answers).await;
    let dir = temp_dir();
    let image = image(dir.path());

    for words in [
        &["--json", "mem", "write", RAM, "00"][..],
        &[
            "--json",
            "flash",
            "program",
            image.to_str().unwrap(),
            "--base-address",
            FLASH,
            "--yes",
        ],
    ] {
        let output = opi_at(&url, words).await;
        assert_eq!(code(&output), Some(6), "{words:?}: {output:?}");
        let error = &document(&output)["error"];
        assert_eq!(
            error["data"]["controller"]["client_id"], "gdb-user",
            "{error}"
        );
    }
    let methods = methods(&requests);
    assert!(
        !methods
            .iter()
            .any(|method| method == "session.attach" || method == "probe.list"),
        "{methods:?}"
    );
}

/// Watch held at a hub request, then interrupted, exit and document
async fn watch_interrupted_at(method: &'static str) -> (Option<i32>, Value) {
    let (url, requests) = recording_hub(true, vec![(method, unanswered())]).await;
    let mut watch = Running::interruptible(&url, &["--json", "session", "watch"]);
    requested(&requests, method, 1).await;
    watch.signalled(interrupt).await
}

/// Exit 0 with the interrupted document of a watch that saw no event
fn assert_watch_interrupted((exit, last): &(Option<i32>, Value)) {
    assert_eq!(*exit, Some(0), "{last}");
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["result"], json!({"ended": "interrupted", "events": 0}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_interrupted_while_subscribing_ends_interrupted_with_no_events() {
    assert_watch_interrupted(&watch_interrupted_at("session.subscribe").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_interrupted_while_connecting_ends_interrupted_with_no_events() {
    assert_watch_interrupted(&watch_interrupted_at("hub.negotiate").await);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_ends_a_watch_interrupted() {
    let hub = hub(false).await;
    let url = url_of(&hub);
    let mut watch = Running::start(&url, &["--json", "session", "watch"]);
    let snapshot = watch.json_line();
    assert_eq!(snapshot["snapshot"]["sessions"], json!([]));
    assert_watch_interrupted(&watch.signalled(common::terminate).await);
    hub.shutdown().await;
}

/// JSON watch of many events and its stdout, unread, returned once full
#[cfg(unix)]
async fn full_stdout_watch() -> (std::process::Child, std::io::PipeReader, tempfile::TempDir) {
    let url = common::hub::fake_hub_with_events(
        common::hub::accepted(),
        Vec::new(),
        common::hub::gdb_block_reads(3_000),
        std::time::Duration::ZERO,
    )
    .await;
    let args = ["--json", "--hub", &url, "session", "watch"];
    let (unread, writer) = std::io::pipe().unwrap();
    let (mut command, data) = common::opi_command(&args);
    let watch = command.stdout(writer.try_clone().unwrap()).spawn().unwrap();
    // The command holds a write end too
    drop(command);
    // Stdout full, one send waiting for room
    common::filled(writer).await;
    (watch, unread, data)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_signal_exits_a_watch_whose_stdout_is_full() {
    let (mut child, _unread, _data) = full_stdout_watch().await;
    interrupt(&child);
    tokio::time::sleep(common::SECOND_SIGNAL_GAP).await;
    // Stall proven: the first signal alone did not end it
    assert!(
        child.try_wait().unwrap().is_none(),
        "ended at the first signal"
    );
    interrupt(&child);
    let exit = common::ended_within(&mut child, common::SIGNAL_MARGIN, "opi session watch").await;
    assert_eq!(exit, Some(0));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_while_a_send_waits_on_full_stdout_drops_that_event() {
    let (mut child, unread, _data) = full_stdout_watch().await;
    interrupt(&child);
    tokio::time::sleep(common::SECOND_SIGNAL_GAP).await;
    // Read on its own thread, so a watch that never ends fails the bound
    let read = common::stdout_lines(unread);
    let exit = common::ended_within(&mut child, common::SIGNAL_MARGIN, "opi session watch").await;
    assert_eq!(exit, Some(0));
    let lines: Vec<String> = read.iter().collect();
    let last: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(last["result"]["ended"], "interrupted", "{last}");
    // Waiting event counted, never shown, snapshot and end not events
    let shown = lines.len() - 2;
    assert_eq!(last["result"]["events"], shown + 1, "{last}");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_whose_pipe_reader_leaves_ends_without_printing() {
    let url = common::hub::fake_hub(accepted(), Vec::new()).await;
    let args = ["--json", "--hub", &url, "session", "watch"];
    let (mut child, _data) = common::spawn(&args);
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut snapshot = String::new();
    tokio::task::block_in_place(|| std::io::BufRead::read_line(&mut stdout, &mut snapshot))
        .unwrap();
    assert!(snapshot.contains("\"snapshot\""), "{snapshot}");
    // Reader leaves on a quiet opi-hub, nothing more is printed
    drop(stdout);
    let exit = common::ended_within(&mut child, common::END_BOUND, "opi session watch").await;
    assert_eq!(exit, Some(0));
}

/// Past the client 60 s silence, test bound
const SILENCE_BOUND: std::time::Duration = std::time::Duration::from_secs(90);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_hub_ends_the_watch_exit_3_connection_closed_naming_close_or_silence() {
    let url = common::hub::fake_hub(accepted(), Vec::new()).await;
    let args = ["--json", "--hub", &url, "session", "watch"];
    let (mut child, _data) = common::spawn(&args);
    let exit = common::ended_within(&mut child, SILENCE_BOUND, "opi session watch").await;
    assert_eq!(exit, Some(3));
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut stdout).unwrap();
    let last: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["error"]["name"], "connection_closed", "{last}");
    let message = last["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with(
            "the watch stopped after 0 event(s): the connection to opi-hub was lost: it closed, \
             or the hub answered nothing for 60 s"
        ),
        "{message}"
    );
}
