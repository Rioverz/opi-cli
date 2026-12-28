//! Failure paths end to end with in-process opi-hub and fake hub

mod common;

use std::io::{BufRead, BufReader, Read};
use std::process::Output;
use std::time::{Duration, Instant};

use common::hub::{
    FLASH, HUB_DEADLINE, RAM, RAM_BASE, STUB_SESSION, TARGET, accepted, client, code, fake_hub,
    fake_hub_with_events, gdb_block_reads, hub, image, logging_hub, opi_at, other_version, stderr,
    stub_status, tuned_hub, url_of,
};
use common::{
    END_BOUND, HeldFlash, LINE_BOUND, Running, UNCERTAIN_LINE, document, ended_within, interrupt,
    last_document, logged, opi_command, own_process_group, spawn, stderr_of, temp_dir,
};
use opi_hub::CommandDeadlines;
use opi_protocol::{ForceApproval, RPC_API_VERSION, SessionId, SessionList};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_ends_with_exit_0_once_its_reader_has_gone() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let (mut child, _data) = spawn(&["--json", "--hub", &url, "session", "watch"]);
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let snapshot = tokio::time::timeout(
        LINE_BOUND,
        tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            (reader, line)
        }),
    )
    .await
    .expect("opi session watch printed its snapshot")
    .unwrap();
    let (reader, line) = snapshot;
    assert!(line.starts_with("{\"snapshot\":"), "{line}");
    // Reader leaves as head -1 does
    drop(reader);

    // Send one event, another client opens session
    let gdb = client(&url, "gdb-user").await;
    let (_session, _) = gdb
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let code = ended_within(&mut child, END_BOUND, "opi session watch").await;
    let stderr = stderr_of(&mut child);
    assert_eq!(code, Some(0), "{stderr}");
    // Closed pipe is no error
    assert!(
        !stderr.contains("opi: error") && !stderr.contains("panicked"),
        "{stderr}"
    );
    gdb.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_one_shot_command_into_a_closed_stdout_keeps_its_exit() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    // Use in-process hub, none started
    let (mut child, _data) = spawn(&["--hub", &url, "probe", "list"]);
    // Close stdout before print, opi-cli prints after opi-hub answers
    drop(child.stdout.take());
    let code = ended_within(&mut child, LINE_BOUND, "opi probe list").await;
    let stderr = stderr_of(&mut child);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        !stderr.contains("opi: error") && !stderr.contains("panicked"),
        "{stderr}"
    );
    hub.shutdown().await;
}

/// Stderr error line, only reason and warning lines after it
fn one_error_line(output: &std::process::Output) -> String {
    let text = stderr(output);
    assert!(text.starts_with("opi: error: "), "{output:?}");
    assert!(
        text.lines()
            .skip(1)
            .all(|line| line.starts_with("opi: reason ") || line.starts_with("opi: warning: ")),
        "{output:?}"
    );
    format!("{}\n", text.lines().next().unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_lost_on_a_command_exits_4_and_names_a_next_step() {
    // opi-hub answer for probe drop during read
    let lost = json!({"error": {"code": -32010, "message": "The probe transport dropped.",
        "data": {"code": "target_lost", "detail": "the probe went away",
            "target_state_uncertain": false, "action": "replug_probe"}}});
    let url = fake_hub(accepted(), vec![("debug.read_memory", lost)]).await;
    let output = opi_at(&url, &["mem", "read", "0x20000000", "4"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let line = one_error_line(&output);
    assert!(line.contains("probe transport dropped"), "{line}");
    assert!(line.contains("opi session status"), "{line}");
    let output = opi_at(&url, &["--json", "mem", "read", "0x20000000", "4"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "transport_loss", "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_of_another_version_exits_3_and_names_both_versions() {
    let url = fake_hub(other_version(), Vec::new()).await;
    let output = opi_at(&url, &["session", "list"]).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(
        one_error_line(&output),
        format!(
            "opi: error: the opi-hub at {url} uses Hub API 9.1.0 and this opi uses \
             {RPC_API_VERSION}, so no command was sent. Connect to an opi-hub of this release.\n"
        )
    );
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "protocol_mismatch", "{error}");
    assert!(error["error"]["code"].is_null(), "{error}");

    // opi-hub answers method with protocol mismatch
    let mismatch = json!({"error": {"code": -32014, "message": "Protocol version mismatch.",
        "data": {"code": "version_incompatible", "action": "fix_setup",
            "target_state_uncertain": false, "origin": "hub"}}});
    let url = fake_hub(accepted(), vec![("session.list", mismatch)]).await;
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "protocol_mismatch", "{error}");
}

/// opi-hub feed line match
fn feed_line(line: &str, what: &str) -> bool {
    line.starts_with("-- ") && line.contains(&format!(" hub {what}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_lost_while_watching_shows_recovering_then_detached_and_the_watch_ends() {
    // Fake hub events, no scripted scenario ends lost read detached
    let changed = |event_seq: u64, run_state: &str, reason: Value| {
        json!({"event_seq": event_seq, "session_id": STUB_SESSION,
            "status": stub_status(run_state, &reason), "time_ms": 1_000 + event_seq})
    };
    let events = vec![
        (
            "session.state_changed",
            changed(2, "recovering", Value::Null),
        ),
        (
            "session.state_changed",
            changed(3, "detached", json!("reattach_failed")),
        ),
    ];
    let url = fake_hub_with_events(accepted(), Vec::new(), events.clone(), Duration::ZERO).await;
    let mut text = Running::start(&url, &["session", "watch", "--session", STUB_SESSION]);
    text.until_line(|line| feed_line(line, "state recovering"));
    text.until_line(|line| feed_line(line, "state detached"));
    let end = text.until_line(|line| line.starts_with("watch ended:"));
    assert_eq!(end, "watch ended: session_closed (2 event(s))");
    assert_eq!(
        ended_within(&mut text.child, LINE_BOUND, "opi session watch").await,
        Some(0)
    );

    // JSON lines carry both events unchanged
    let mut lines = Running::start(
        &url,
        &["--json", "session", "watch", "--session", STUB_SESSION],
    );
    for (method, params) in &events {
        let line = lines.until_line(|line| line.starts_with("{\"method\":"));
        let line: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(line["method"], *method, "{line}");
        assert_eq!(line["params"], *params, "{line}");
    }
    assert_eq!(
        ended_within(&mut lines.child, LINE_BOUND, "opi session watch --json").await,
        Some(0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_lost_and_recovered_while_watching_shows_it_and_the_watch_goes_on() {
    // opi-hub order on worker loss is recovered, recovering, running (a rebuild attaches
    // without reset)
    // Allow one crash rebuild
    let hub = tuned_hub(
        &["crash-on-read"],
        CommandDeadlines::uniform(HUB_DEADLINE),
        1,
    )
    .await;
    let url = url_of(&hub);
    let gdb = client(&url, "gdb-user").await;
    let (session, _) = gdb
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let id = session.id().to_string();
    let mut text = Running::start(&url, &["session", "watch", "--session", &id]);
    // Wait for snapshot so loss is not missed
    text.until_line(|_| true);
    let _ = session.read_memory(0x2000_0000, 4, None).await;
    let recovered = text.until_line(|line| feed_line(line, "recovered:"));
    assert!(recovered.contains("(target epoch "), "{recovered}");
    text.until_line(|line| feed_line(line, "state recovering"));
    text.until_line(|line| feed_line(line, "state running"));
    // Watch goes on
    assert!(text.child.try_wait().unwrap().is_none());
    gdb.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_while_gdb_reads_fold_prints_the_fold_before_the_end() {
    // Reads faster than fold gap, fold open at Ctrl-C and end flushes it
    let url = fake_hub_with_events(
        accepted(),
        Vec::new(),
        gdb_block_reads(4_000),
        Duration::from_millis(2),
    )
    .await;
    let args = ["--hub", &url, "session", "watch", "--session", STUB_SESSION];
    let (mut command, _data) = opi_command(&args);
    own_process_group(&mut command);
    let mut child = command.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    assert!(first.starts_with("watching 1 session(s)"), "{first}");
    std::thread::sleep(Duration::from_millis(500));
    interrupt(&child);
    let code = ended_within(&mut child, LINE_BOUND, "opi session watch").await;
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert_eq!(code, Some(0), "{rest}");
    let lines: Vec<&str> = rest.lines().collect();
    let end = lines
        .iter()
        .position(|line| line.starts_with("watch ended: interrupted"))
        .unwrap_or_else(|| panic!("no end line: {rest}"));
    let fold = lines
        .iter()
        .position(|line| line.contains(" gdb read ") && line.contains(" reads)"))
        .unwrap_or_else(|| panic!("no fold line: {rest}"));
    assert!(fold < end, "{rest}");
}

// opi-hub error rows through opi-cli process

/// Memory deadline between first two stall stop points
const STALL_DEADLINE: Duration = Duration::from_millis(600);
/// Largest read opi-cli takes, 16 stalled chunks
const STALL_READ_BYTES: &str = "16384";
/// Bytes of one stalled chunk
const CHUNK_BYTES: usize = 1024;
/// Stalled write chunks beyond what deadline lets land
const STALL_CHUNKS: usize = 6;

/// Assert failed run JSON members and stderr reason lines
fn assert_row(output: &Output, code: i32, reason: &str, action: &str, uncertain: bool) -> Value {
    let document = last_document(output);
    let error = document["error"].clone();
    assert_eq!(error["code"], code, "{document}");
    assert_eq!(error["reason"], reason, "{document}");
    assert_eq!(error["action"], action, "{document}");
    assert_eq!(error["target_state_uncertain"], uncertain, "{document}");
    let text = stderr(output);
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.starts_with("opi: error: "))
        .unwrap_or_else(|| panic!("no error line: {text}"));
    let reason_line = format!("opi: reason {reason}, action {action}");
    let mut wanted = vec![reason_line.as_str()];
    if uncertain {
        wanted.push(UNCERTAIN_LINE);
    }
    assert_eq!(lines[at + 1..], wanted, "{text}");
    error
}

/// Detached reason of a session once the hub has detached it
async fn detached_reason(url: &str, id: SessionId) -> Value {
    let watcher = client(url, "watcher").await;
    let started = Instant::now();
    loop {
        let sessions = watcher.call::<SessionList>(()).await.unwrap().sessions;
        let status = sessions
            .iter()
            .find(|status| status.session_id == id)
            .map_or_else(
                || panic!("session {id} gone: {sessions:?}"),
                |status| serde_json::to_value(status).unwrap(),
            );
        if status["run_state"] == "detached" {
            watcher.close().await;
            return status["detached_reason"].clone();
        }
        assert!(started.elapsed() < LINE_BOUND, "never detached: {status}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Id of session with no controller
async fn free_session(url: &str) -> SessionId {
    common::hub::unowned_session(url, TARGET, None, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memory_deadline_exits_11_on_a_read_and_9_on_a_write_on_their_rows() {
    let deadlines = CommandDeadlines {
        memory: STALL_DEADLINE,
        ..CommandDeadlines::uniform(HUB_DEADLINE)
    };
    let hub = tuned_hub(&["stall-between-chunks"], deadlines, 0).await;
    let url = url_of(&hub);
    free_session(&url).await;
    // Stopped read changes nothing
    let output = opi_at(&url, &["--json", "mem", "read", RAM, STALL_READ_BYTES]).await;
    assert_eq!(code(&output), Some(11), "{}", stderr(&output));
    assert_row(&output, -32023, "deadline_exceeded", "retry_later", false);
    // Stopped write after some chunks landed
    let bytes = "00".repeat(STALL_CHUNKS * CHUNK_BYTES);
    let output = opi_at(&url, &["--json", "mem", "write", RAM, &bytes]).await;
    assert_eq!(code(&output), Some(9), "{}", stderr(&output));
    let error = assert_row(&output, -32023, "deadline_exceeded", "check_target", true);
    let landed = error["data"]["completed_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("{error}"));
    assert!(
        landed > 0 && landed < (STALL_CHUNKS * CHUNK_BYTES) as u64,
        "{error}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_crash_exits_9_on_a_read_and_on_a_flash_on_their_rows() {
    let dir = temp_dir();
    let image = image(dir.path());
    let file = image.to_str().unwrap();
    // Crash on read, then on flash
    for (scenario, words, action) in [
        (
            "crash-on-read",
            vec!["--json", "mem", "read", RAM, "4"],
            "reattach",
        ),
        (
            "crash-on-flash",
            // Accept failed check of unnamed scripted silicon
            vec![
                "--json",
                "flash",
                "program",
                file,
                "--base-address",
                FLASH,
                "--yes",
            ],
            "check_target",
        ),
    ] {
        let hub = hub(&[scenario]).await;
        let url = url_of(&hub);
        free_session(&url).await;
        let output = opi_at(&url, &words).await;
        assert_eq!(code(&output), Some(9), "{scenario}: {}", stderr(&output));
        assert_row(&output, -32025, "worker_crashed", action, true);
        hub.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_that_loses_the_probe_gives_the_replug_and_detached_rows() {
    let dir = temp_dir();
    // Killed worker keeps hold file so no rebuild opens probe
    let hold = dir.path().join("probe.hold");
    let args = ["crash-on-read", "--probe-hold", hold.to_str().unwrap()];
    let hub = tuned_hub(&args, CommandDeadlines::uniform(HUB_DEADLINE), 1).await;
    let url = url_of(&hub);
    let id = free_session(&url).await;
    // Rebuild loses probe
    let output = opi_at(&url, &["--json", "mem", "read", RAM, "4"]).await;
    assert_eq!(code(&output), Some(9), "{}", stderr(&output));
    assert_row(&output, -32025, "worker_crashed", "reattach", true);
    assert_eq!(detached_reason(&url, id).await, "probe_needs_replug");
    // Attach refused until replug
    let output = opi_at(&url, &["--json", "session", "attach", "--target", TARGET]).await;
    assert_eq!(code(&output), Some(9), "{}", stderr(&output));
    let error = assert_row(&output, -32018, "probe_needs_replug", "replug_probe", true);
    assert_eq!(error["data"]["probe"], "scripted-probe", "{error}");
    hub.shutdown().await;

    // Replacement worker known by command log acts on restart only
    let log = dir.path().join("commands.log");
    let args = [
        "probe-swapped-on-restart",
        "--command-log",
        log.to_str().unwrap(),
    ];
    let hub = tuned_hub(&args, CommandDeadlines::uniform(HUB_DEADLINE), 1).await;
    let url = url_of(&hub);
    let id = free_session(&url).await;
    let lost = opi_at(&url, &["--json", "mem", "read", RAM, "4"]).await;
    assert_eq!(code(&lost), Some(4), "{}", stderr(&lost));
    // Wait for detach of any reason
    detached_reason(&url, id).await;
    // Command on detached session
    let id = id.to_string();
    let output = opi_at(&url, &["--json", "debug", "halt", "--session", &id]).await;
    assert_eq!(code(&output), Some(5), "{}", stderr(&output));
    assert_row(&output, -32012, "session_detached", "reattach", false);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_or_read_cancelled_by_its_client_leaving_shows_its_row_on_the_watch() {
    // Cancelled write, then read
    for (case, action, uncertain) in [("write", "check_target", true), ("read", "stop", false)] {
        let dir = temp_dir();
        let log = dir.path().join("commands.log");
        let hub = logging_hub("stall-between-chunks", &log).await;
        let url = url_of(&hub);
        let owner = client(&url, "owner").await;
        let (session, _) = owner
            .attach("scripted-probe", Some(TARGET), None, true, None)
            .await
            .unwrap();
        let id = session.id().to_string();
        let mut text = Running::interruptible(&url, &["session", "watch", "--session", &id]);
        let mut lines =
            Running::interruptible(&url, &["--json", "session", "watch", "--session", &id]);
        // Subscribe both watches before cancel
        text.until_line(|_| true);
        lines.until_line(|_| true);
        let length = STALL_CHUNKS * CHUNK_BYTES;
        let call = async {
            if case == "write" {
                session
                    .write_memory(RAM_BASE, vec![0; length], None)
                    .await
                    .map(drop)
            } else {
                session.read_memory(RAM_BASE, length, None).await.map(drop)
            }
        };
        let tag = format!("{case}_memory");
        tokio::select! {
            ended = call => panic!("{case} ended before its client left: {ended:?}"),
            () = logged(&log, &tag) => {}
        }
        // Leave with the call in flight
        drop(owner);
        let line = text.until_line(|line| line.contains(" hub cancelled"));
        let mut tail = format!(": cancelled, action {action}");
        if uncertain {
            tail = format!(
                "{tail}; {}",
                UNCERTAIN_LINE.strip_prefix("opi: warning: ").unwrap()
            );
        }
        assert!(line.ends_with(&tail), "{case}: {line}");
        let event = lines.until_line(|line| line.contains("\"phase\":\"cancelled\""));
        let event: Value = serde_json::from_str(&event).unwrap();
        let error = &event["params"]["error"];
        assert_eq!(error["code"], "cancelled", "{case}: {event}");
        assert_eq!(error["action"], action, "{case}: {event}");
        assert_eq!(
            error["target_state_uncertain"], uncertain,
            "{case}: {event}"
        );
        assert_eq!(
            error["completed_bytes"].is_u64(),
            uncertain,
            "{case}: {event}"
        );
        for (mut watch, mode) in [(text, "text"), (lines, "json")] {
            interrupt(&watch.child);
            let code = ended_within(&mut watch.child, LINE_BOUND, "opi session watch").await;
            assert_eq!(code, Some(0), "{case} {mode}");
            if mode == "text" {
                watch.until_line(|line| line.starts_with("watch ended: interrupted"));
            }
        }
        hub.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flash_seized_before_its_safe_point_finishes_exit_0_and_notes_the_release() {
    let mut held = HeldFlash::start("flasher", false).await;
    let id = held.id;
    // Seize while worker holds flash
    let taker = client(&held.url, "taker").await;
    taker
        .session(id)
        .force_control(ForceApproval::Interactive, "seize test")
        .await
        .unwrap();
    let output = held.finish().await;
    assert_eq!(code(&output), Some(0), "{}", stderr(&output));
    let document = last_document(&output);
    assert_eq!(document["ok"], true, "{document}");
    let text = stderr(&output);
    let note = format!("control of session {id} was not released");
    assert!(
        text.lines().last().is_some_and(|line| line.contains(&note)),
        "{text}"
    );
    taker.close().await;
    held.hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_action_word_reads_stop_and_the_word_stays_in_the_data() {
    let busy = json!({"error": {"code": -32012, "message": "The session is busy.",
        "data": {"code": "busy", "action": "wait_for_the_moon",
            "target_state_uncertain": false, "origin": "hub"}}});
    let url = fake_hub(accepted(), vec![("debug.read_memory", busy)]).await;
    let output = opi_at(&url, &["--json", "mem", "read", RAM, "4"]).await;
    // Exit of the code, as for stop
    assert_eq!(code(&output), Some(5), "{}", stderr(&output));
    let error = assert_row(&output, -32012, "busy", "stop", false);
    assert_eq!(error["data"]["action"], "wait_for_the_moon", "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_or_releasing_probe_gives_one_advice_and_keeps_its_exit() {
    // The messages opi-hub sends; the busy one already says what to do
    let busy = "probe is busy: p: it is open in another program, or this user has no access to it; \
                close that program or check the device's access rights, then retry";
    let releasing = "the last session's worker on this probe is still stopping";
    let later = "; the last session's worker is still stopping: try again in a few seconds";
    // Both codes a hub sends each reason with
    let cases = [
        (-32010, "busy_device", "fix_setup", 4, busy, ""),
        (-32015, "busy_device", "fix_setup", 4, busy, ""),
        (
            -32012,
            "probe_releasing",
            "retry_later",
            11,
            releasing,
            later,
        ),
        (
            -32015,
            "probe_releasing",
            "retry_later",
            11,
            releasing,
            later,
        ),
    ];
    for (number, reason, action, exit, message, step) in cases {
        let refused = json!({"error": {"code": number, "message": message,
            "data": {"code": reason, "action": action,
                "target_state_uncertain": false, "origin": "hub"}}});
        let url = fake_hub(accepted(), vec![("debug.read_memory", refused)]).await;
        let read = ["mem", "read", "0x20000000", "4"];
        let output = opi_at(&url, &read).await;
        assert_eq!(code(&output), Some(exit), "{number} {reason}: {output:?}");
        let said = format!("{message}{step}");
        let line = one_error_line(&output);
        assert!(line.ends_with(&format!("{said}\n")), "{output:?}");
        let output = opi_at(&url, &[&["--json"], &read[..]].concat()).await;
        assert_eq!(code(&output), Some(exit), "{number} {reason}: {output:?}");
        let error = document(&output);
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.ends_with(&said), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_against_a_named_hub_of_another_version_says_to_fix_the_error_below() {
    let url = fake_hub(other_version(), Vec::new()).await;
    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(
            "OPI setup: no working opi-hub (protocol_mismatch)\n\
             Fix: fix the error below, then retry.\nRetry: opi doctor\n"
        ),
        "{stdout}"
    );
    for wrong in ["Hub log", "runs and answers"] {
        assert!(!stdout.contains(wrong), "{wrong}: {stdout}");
    }
    let text = stderr(&output);
    assert!(
        text.contains(&format!(
            "the opi-hub at {url} uses Hub API 9.1.0 and this opi uses {RPC_API_VERSION}, so no \
             command was sent. Connect to an opi-hub of this release."
        )),
        "{text}"
    );
}
