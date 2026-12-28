//! GDB command against in-process opi-hub with raw RSP client as GDB

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use common::hub::{
    STUB_SESSION, TARGET, UNATTENDED_HINT, UNATTENDED_REFUSAL, attach, catalog, client, code, hub,
    hub_with, listing, methods, one_probe, opi_at, opted_in_hub, params_of, pin, recording_hub,
    scripted_worker, serve, stderr, stdout, stub_status, url_of, worker_config,
};
use common::{HeldFlash, document, example};
use opi_hub::{ConnectionState, ProbeRecord, RpcState, ScriptedDiscoverySource};
use opi_protocol::{SessionId, SessionStatus};

/// Scripted worker probe
const PROBE: &str = "scripted-probe";

/// GDB packet with checksum
fn packet(body: &str) -> Vec<u8> {
    let sum = body.bytes().fold(0u8, u8::wrapping_add);
    format!("${body}#{sum:02x}").into_bytes()
}

/// Enter door as GDB, first answer, stream kept open
async fn enter(address: &str) -> (TcpStream, String) {
    let address = address.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(&address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(&packet("qSupported:multiprocess+;swbreak+"))
            .unwrap();
        let mut answer = Vec::new();
        let mut chunk = [0u8; 1024];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(hash) = answer.iter().position(|byte| *byte == b'#')
                && answer.len() >= hash + 3
            {
                break;
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => answer.extend_from_slice(&chunk[..read]),
            }
        }
        (stream, String::from_utf8_lossy(&answer).into_owned())
    })
    .await
    .unwrap()
}

/// Door address from GDB command line
fn address(line: &str) -> String {
    let address = line
        .strip_prefix("target extended-remote ")
        .and_then(|rest| rest.strip_suffix('\n'))
        .unwrap_or_else(|| panic!("not the one line: {line:?}"));
    assert!(address.starts_with("127.0.0.1:"), "{line:?}");
    address.to_owned()
}

/// Session status seen by another client
async fn status(url: &str, id: SessionId) -> SessionStatus {
    let observer = client(url, "observer").await;
    let status = observer.session(id).status().await.unwrap();
    observer.close().await;
    status
}

async fn only_session(url: &str) -> SessionId {
    let observer = client(url, "observer").await;
    let sessions = observer
        .call::<opi_protocol::SessionList>(())
        .await
        .unwrap()
        .sessions;
    observer.close().await;
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    sessions[0].session_id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gdb_prints_one_line_a_gdb_enters_there_and_a_second_run_joins() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["--client-id", "bench-gdb", "gdb"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let first = address(&stdout(&output));
    let id = only_session(&url).await;

    // Second run joins open session at same door
    let output = opi_at(&url, &["--client-id", "bench-gdb", "gdb"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(address(&stdout(&output)), first);
    assert!(
        stderr(&output).contains(&format!("joined open session {id}")),
        "{output:?}"
    );

    // JSON session status with door, port masked
    let output = opi_at(&url, &["--json", "--client-id", "bench-gdb", "gdb"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let found = document(&output);
    assert_eq!(found["result"]["gdb_address"], first.as_str(), "{found}");
    pin("gdb-ok", found);

    // GDB enters and holds session under name
    let (_gdb, answer) = enter(&first).await;
    assert!(answer.starts_with("+$PacketSize="), "{answer}");
    let owner = status(&url, id).await.controller.expect("GDB holds it");
    assert_eq!(owner.client_id.as_deref(), Some("bench-gdb"), "{owner:?}");
    assert_eq!(
        serde_json::to_value(&owner.kind).unwrap(),
        "gdb",
        "{owner:?}"
    );

    // Further run refused naming GDB holder
    let output = opi_at(&url, &["gdb"]).await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    assert!(stdout(&output).is_empty(), "{output:?}");
    assert!(
        stderr(&output).contains("controlled by bench-gdb (gdb)"),
        "{output:?}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_rpc_holder_refuses_gdb_and_force_frees_the_session_for_it() {
    let hub = opted_in_hub(&["success"]).await;
    let url = url_of(&hub);
    let holder = client(&url, "holder").await;
    let (held, _) = holder
        .attach(PROBE, Some(TARGET), None, true, None)
        .await
        .unwrap();

    // Exit 6 naming holder, address only in JSON data
    let output = opi_at(&url, &["gdb"]).await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    assert!(stdout(&output).is_empty(), "{output:?}");
    assert!(
        stderr(&output).contains(&format!(
            "session {} is controlled by holder (rpc); GDB would be refused (use --force --reason)",
            held.id()
        )),
        "{output:?}"
    );
    let output = opi_at(&url, &["--json", "gdb"]).await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "session_controlled", "{refused}");
    assert!(
        refused["error"]["data"]["status"]["gdb_address"].is_string(),
        "{refused}"
    );

    // Force without reason is usage error, nothing moves
    let output = opi_at(&url, &["gdb", "--force", "--yes"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");

    // Force frees session, old holder write is one-shot and GDB enters
    let output = opi_at(&url, &["gdb", "--force", "--reason", "x", "--yes"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let door = address(&stdout(&output));
    held.halt(None).await.unwrap();
    assert_eq!(status(&url, held.id()).await.controller, None, "still free");
    let (_gdb, answer) = enter(&door).await;
    assert!(answer.starts_with("+$PacketSize="), "{answer}");

    holder.close().await;
    hub.shutdown().await;
}

/// A forced GDB run while a flash runs notes the flash on stderr only
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forced_gdb_during_a_flash_notes_the_running_command_on_stderr() {
    let mut held = HeldFlash::start("flasher", true).await;
    let output = opi_at(&held.url, &["gdb", "--force", "--reason", "x", "--yes"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    address(&stdout(&output));
    let text = stderr(&output);
    let notes: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("opi: note: flash.program (operation "))
        .collect();
    assert_eq!(notes.len(), 1, "{text}");
    let note = notes[0];
    let (operation, rest) = note.split_once(')').unwrap();
    assert_eq!(
        rest,
        " from flasher (rpc) is still running; its result comes as a session.operation event"
    );

    let output = held.finish().await;
    assert_eq!(code(&output), Some(0), "{}", stderr(&output));
    let document = common::last_document(&output);
    assert_eq!(
        document["result"]["operation_id"].to_string(),
        operation,
        "{document}"
    );
    held.hub.shutdown().await;
}

/// Force with yes on a hub without opt-in is refused with the hint
/// The holder keeps the session
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_yes_force_on_a_hub_without_the_opt_in_is_refused_and_the_holder_keeps_it() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let holder = client(&url, "holder").await;
    let (held, _) = holder
        .attach(PROBE, Some(TARGET), None, true, None)
        .await
        .unwrap();

    let output = opi_at(&url, &["gdb", "--force", "--reason", "x", "--yes"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert!(stdout(&output).is_empty(), "{output:?}");
    let stderr = stderr(&output);
    assert!(stderr.contains(UNATTENDED_REFUSAL), "{output:?}");
    assert!(stderr.contains(UNATTENDED_HINT), "{output:?}");
    assert_eq!(
        status(&url, held.id())
            .await
            .controller
            .map(|owner| owner.client_id),
        Some(Some("holder".to_owned())),
        "the lease did not move"
    );

    holder.close().await;
    hub.shutdown().await;
}

/// Yes without force is usage error before opi-hub call
#[test]
fn gdb_yes_without_force_is_a_usage_error() {
    let output = common::opi(&["gdb", "--yes"], &[]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(stderr(&output).contains("--force"), "{output:?}");
}

/// Fallback port noted once on stderr for probe without serial
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_door_on_a_fallback_port_is_said_on_stderr_and_stdout_stays_one_line() {
    let ports = common::temp_dir();
    let hub = serve(
        RpcState::with_discovery(
            worker_config(scripted_worker(), &["success"]),
            catalog(),
            Box::new(ScriptedDiscoverySource::probes(vec![ProbeRecord {
                selector: PROBE.into(),
                serial: None,
                firmware: None,
                capabilities: Vec::new(),
                connection_state: ConnectionState::Available,
            }])),
        )
        .with_gdb_ports(ports.path()),
    )
    .await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["gdb"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let door = address(&stdout(&output));
    assert_eq!(
        stderr(&output)
            .lines()
            .filter(|line| line.contains("(fallback)"))
            .collect::<Vec<_>>(),
        [format!(
            "opi: note: GDB door on {door}, not this probe's fixed port (fallback)"
        )],
        "{output:?}"
    );
    let output = opi_at(&url, &["--json", "gdb"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        document(&output)["result"]["gdb_port_fallback"],
        true,
        "{output:?}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_probes_and_no_probe_flag_exit_2_naming_both() {
    let record = |selector: &str| ProbeRecord {
        selector: selector.into(),
        serial: Some(format!("{selector}-serial")),
        firmware: None,
        capabilities: Vec::new(),
        connection_state: ConnectionState::Available,
    };
    let hub = serve(RpcState::with_discovery(
        worker_config(scripted_worker(), &["success"]),
        catalog(),
        Box::new(ScriptedDiscoverySource::probes(vec![
            record("probe-a"),
            record("probe-b"),
        ])),
    ))
    .await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["--json", "gdb"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = document(&output);
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("probe-a") && message.contains("probe-b"),
        "{refused}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_picks_the_door_of_that_session_among_two() {
    let hub = hub_with(example("two_probe_worker"), &["success"]).await;
    let url = url_of(&hub);
    let first = attach(&url, &["--probe", "scripted-probe"]).await;
    let second = attach(&url, &["--probe", "scripted-probe-2"]).await;

    let mut doors = Vec::new();
    for id in [&first, &second] {
        let output = opi_at(&url, &["gdb", "--session", id]).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let door = address(&stdout(&output));
        let status = status(&url, id.parse().unwrap()).await;
        assert_eq!(status.gdb_address.as_deref(), Some(door.as_str()));
        assert!(
            stderr(&output).contains(&format!("joined open session {id}")),
            "{output:?}"
        );
        doors.push(door);
    }
    assert_ne!(doors[0], doors[1]);
    hub.shutdown().await;
}

/// Session id no hub opened
const UNKNOWN_SESSION: &str = "sess-ffffffffffffffffffffffffffffffff";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_not_open_or_with_no_probe_exits_2_and_attaches_nothing() {
    // The stub's one session has no probe in its status
    let mut answers = listing(&[stub_status("halted", &serde_json::Value::Null)]);
    answers.push(("probe.list", one_probe()));
    let (url, seen) = recording_hub(true, answers).await;
    for (id, name, text) in [
        (UNKNOWN_SESSION, "unknown_session", "is not open".to_owned()),
        (
            STUB_SESSION,
            "usage",
            format!("session {STUB_SESSION} has no probe; opi gdb needs one"),
        ),
    ] {
        let output = opi_at(&url, &["--json", "gdb", "--session", id]).await;
        assert_eq!(code(&output), Some(2), "{id}: {output:?}");
        let refused = document(&output);
        assert_eq!(refused["error"]["name"], name, "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(id) && message.contains(&text), "{message}");
    }
    assert!(!methods(&seen).contains(&"session.attach".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_with_probe_is_a_usage_error_and_reaches_no_hub() {
    let (url, seen) = recording_hub(true, Vec::new()).await;
    let words = ["gdb", "--session", UNKNOWN_SESSION, "--probe", PROBE];
    let output = opi_at(&url, &words).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let text = stderr(&output);
    assert!(
        text.contains("--session") && text.contains("--probe") && text.contains("cannot be used"),
        "{text}"
    );
    assert_eq!(methods(&seen), Vec::<String>::new());
}

/// Way back to opi gdb after the hint
const GDB_AGAIN: &str = "then run `opi gdb` again";

/// Probe, no session, attach refused -32015 with this reason
fn unidentified(reason: Option<&str>) -> Vec<(&'static str, serde_json::Value)> {
    let mut data = serde_json::json!({"action": "stop", "target_state_uncertain": false});
    if let Some(reason) = reason {
        data["code"] = reason.into();
    }
    let refusal = serde_json::json!({"error": {"code": -32015,
        "message": "the chip could not be identified", "data": data}});
    vec![
        ("probe.list", one_probe()),
        (
            "session.list",
            serde_json::json!({"result": {"sessions": []}}),
        ),
        ("session.attach", refusal),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chip_that_cannot_be_identified_exits_4_and_says_to_name_the_target() {
    let (url, seen) = recording_hub(true, unidentified(Some("not_detected"))).await;
    let output = opi_at(&url, &["--json", "gdb"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "detection_failed", "{error}");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("--target NAME"), "{message}");
    assert!(message.contains(GDB_AGAIN), "{message}");
    // The attach is the last call and names no target
    assert_eq!(
        methods(&seen).last().map(String::as_str),
        Some("session.attach")
    );
    let attach = params_of(&seen, "session.attach");
    assert!(attach[0]["target"].is_null(), "{attach:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_message_ending_in_a_full_stop_takes_the_hint_with_no_doubled_stop() {
    let mut answers = unidentified(Some("not_detected"));
    let refusal = &mut answers.last_mut().unwrap().1;
    refusal["error"]["message"] = "Target auto-detection failed.".into();
    let (url, _seen) = recording_hub(true, answers).await;
    let output = opi_at(&url, &["--json", "gdb"]).await;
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
    assert!(message.ends_with(GDB_AGAIN), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detection_failure_with_no_reason_exits_4_with_no_hint() {
    let (url, _seen) = recording_hub(true, unidentified(None)).await;
    let output = opi_at(&url, &["--json", "gdb"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let message = document(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!message.contains("--target NAME"), "{message}");
    assert!(!message.contains(GDB_AGAIN), "{message}");
}
