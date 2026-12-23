//! Call stack command against in-process opi-hub and a recording stub

mod common;

use std::fmt::Write;
use std::path::{Path, PathBuf};

use common::hub::{
    STUB_SESSION, TARGET, client, code, controller, log_lines, logging_hub, methods, opi_at, pin,
    recording_hub, session_answers, state_refusal, stderr, stdout, unowned_session, url_of,
};
use common::{document, opi, temp_dir};
use opi_protocol::MAX_REQUEST_MESSAGE_BYTES;
use serde_json::{Value, json};

const MORE_FRAMES: &str = "more frames may follow; --max-frames raises the limit (at most 256)";
const HALT_HINT: &str = "halt it first: opi debug halt";
const ELF_HINT: &str = "pass --elf with the ELF you flashed";
/// Raw bytes of one whole request message: base64 makes them too large to go inline, so only an upload carries them
const OVER_ONE_REQUEST: usize = MAX_REQUEST_MESSAGE_BYTES;

// File the scripted worker loads (it checks the ELF magic only)
fn elf_file(dir: &Path) -> PathBuf {
    let path = dir.join("app.elf");
    std::fs::write(&path, b"\x7fELF\x01\x01\x01\x00\xa5\xa5\xa5\xa5").unwrap();
    path
}

// Line of a frame as a person reads it
fn line_of(index: usize, frame: &Value) -> String {
    let mut line = format!(
        "#{index} {} @ 0x{:08x}",
        frame["function"].as_str().unwrap(),
        frame["pc"].as_u64().unwrap()
    );
    if frame["inlined"] == true {
        line.push_str(" (inline)");
    }
    if let Some(at) = frame.get("location") {
        write!(line, " {}", at["file"].as_str().unwrap()).unwrap();
        for member in ["line", "column"] {
            if let Some(number) = at.get(member) {
                write!(line, ":{number}").unwrap();
            }
        }
    }
    line
}

// Load then walk, a later walk uses the kept load, text follows frames
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loaded_elf_gives_the_frames_and_stays_for_the_next_walk() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;
    let elf = elf_file(dir.path());
    let elf = elf.to_str().unwrap();
    assert_eq!(code(&opi_at(&url, &["debug", "halt"]).await), Some(0));

    let output = opi_at(&url, &["--json", "stack", "--elf", elf]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let loaded = document(&output);
    let result = &loaded["result"];
    assert_eq!(result["session_id"], id.to_string(), "{loaded}");
    assert_eq!(result["loaded"], json!({"elf_bytes": 12}), "{loaded}");
    assert_eq!(result["truncated"], false, "{loaded}");
    let frames = result["frames"].as_array().unwrap().clone();
    let names: Vec<_> = frames.iter().map(|frame| &frame["function"]).collect();
    assert_eq!(names, ["scripted_leaf", "scripted_inline", "scripted_main"]);
    pin("stack-loaded", loaded);
    let watcher = client(&url, "watcher").await;
    assert_eq!(controller(&watcher, id).await, None, "control given back");
    watcher.close().await;

    let output = opi_at(&url, &["--json", "stack"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let walked = document(&output);
    assert!(walked["result"].get("loaded").is_none(), "{walked}");
    assert_eq!(walked["result"]["frames"], json!(frames), "{walked}");
    pin("stack-ok", walked);

    // Leaf has a column, inline has none, main has no location
    assert!(frames[0]["location"]["column"].is_u64(), "{frames:?}");
    assert!(frames[1]["location"].get("column").is_none(), "{frames:?}");
    assert!(frames[2].get("location").is_none(), "{frames:?}");
    let lines: Vec<_> = frames
        .iter()
        .enumerate()
        .map(|(index, frame)| line_of(index, frame))
        .collect();
    assert_eq!(lines[1].matches("(inline)").count(), 1, "{lines:?}");
    let output = opi_at(&url, &["stack"]).await;
    assert_eq!(stdout(&output).lines().collect::<Vec<_>>(), lines);
    let output = opi_at(&url, &["stack", "--max-frames", "2"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output).lines().collect::<Vec<_>>(),
        [&lines[0], &lines[1], MORE_FRAMES]
    );
    let output = opi_at(&url, &["stack", "--elf", elf]).await;
    let text = stdout(&output);
    let mut told = text.lines();
    assert_eq!(
        told.next(),
        Some(format!("debug info loaded from {elf} (12 bytes)").as_str())
    );
    assert_eq!(told.collect::<Vec<_>>(), lines);
    hub.shutdown().await;
}

// Missing load and running core exit 5 with their hints, none halted
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_walk_exits_5_with_its_hint_and_leaves_the_core_running() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;
    let elf = elf_file(dir.path());
    let elf = elf.to_str().unwrap();
    assert_eq!(code(&opi_at(&url, &["debug", "run"]).await), Some(0));

    // Scripted worker tells a missing load before a running core
    for (words, reason, hint) in [
        (&["stack"][..], "no_debug_info", ELF_HINT),
        (&["stack", "--elf", elf], "core_not_halted", HALT_HINT),
        (&["stack"], "core_not_halted", HALT_HINT),
    ] {
        let output = opi_at(&url, &[&["--json"], words].concat()).await;
        assert_eq!(code(&output), Some(5), "{words:?} {output:?}");
        let error = &document(&output)["error"];
        assert_eq!(error["reason"], reason, "{error}");
        assert!(
            error["message"].as_str().unwrap().ends_with(hint),
            "{error}"
        );
        let output = opi_at(&url, words).await;
        assert_eq!(code(&output), Some(5), "{words:?} {output:?}");
        assert!(stderr(&output).contains(hint), "{output:?}");
    }
    let halts = |line: &String| line.starts_with("halt") || line.starts_with("reset");
    assert!(!log_lines(&log).iter().any(halts), "{:?}", log_lines(&log));
    let output = opi_at(&url, &["--json", "debug", "stop-reason"]).await;
    let status = document(&output);
    assert_eq!(status["result"]["run_state"], "running", "{status}");
    hub.shutdown().await;
}

// After the session pick a refused walk is the only request
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_walk_sends_the_stack_trace_and_nothing_else() {
    let mut answers = session_answers();
    answers.push((
        "debug.stack_trace",
        state_refusal("core_not_halted", "fix_request"),
    ));
    let (url, seen) = recording_hub(true, answers).await;
    let output = opi(&["--hub", &url, "stack", "--max-frames", "256"], &[]);
    assert_eq!(code(&output), Some(5), "{output:?}");
    let sent = methods(&seen);
    let picked = sent.iter().position(|method| method == "session.list");
    assert_eq!(
        sent[picked.unwrap() + 1..],
        ["debug.stack_trace"],
        "{sent:?}"
    );
    let params = common::hub::params_of(&seen, "debug.stack_trace");
    assert_eq!(params[0]["session_id"], STUB_SESSION);
    assert_eq!(params[0]["max_frames"], 256);
}

// Load is sent inside a control lease, given back after a refusal
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_is_sent_between_taking_and_giving_back_control() {
    let dir = temp_dir();
    let mut answers = session_answers();
    answers.push((
        "debug.load_debug_info",
        state_refusal("invalid_debug_info", "fix_request"),
    ));
    let (url, seen) = recording_hub(true, answers).await;
    let elf = elf_file(dir.path());
    let output = opi(
        &["--hub", &url, "stack", "--elf", elf.to_str().unwrap()],
        &[],
    );
    assert_eq!(code(&output), Some(5), "{output:?}");
    let sent = methods(&seen);
    let picked = sent.iter().position(|method| method == "session.list");
    assert_eq!(
        sent[picked.unwrap() + 1..],
        [
            // The ELF goes up first, the load names it inside the lease
            "upload.create",
            "upload.append",
            "session.acquire_control",
            "debug.load_debug_info",
            // A refused load leaves the upload owed; the next call (the release) discards it first
            "upload.discard",
            "session.release_control"
        ],
        "{sent:?}"
    );
}

/// An ELF over the old one-request limit is loaded whole by upload
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_elf_over_the_old_request_limit_is_loaded_whole_by_upload() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;
    assert_eq!(code(&opi_at(&url, &["debug", "halt"]).await), Some(0));
    let elf = dir.path().join("large.elf");
    let mut bytes = b"\x7fELF\x01\x01\x01\x00".to_vec();
    bytes.extend((bytes.len()..OVER_ONE_REQUEST).map(|at| u8::try_from(at % 251).unwrap()));
    std::fs::write(&elf, &bytes).unwrap();

    let output = opi_at(&url, &["--json", "stack", "--elf", elf.to_str().unwrap()]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let loaded = document(&output);
    assert_eq!(
        loaded["result"]["loaded"],
        json!({"elf_bytes": bytes.len()}),
        "{loaded}"
    );
    assert!(
        !loaded["result"]["frames"].as_array().unwrap().is_empty(),
        "{loaded}"
    );
    hub.shutdown().await;
}

// Bad limit or file is a usage error, nothing loaded or walked
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_limit_or_file_is_a_usage_error_that_sends_no_walk() {
    let dir = temp_dir();
    let (url, seen) = recording_hub(true, session_answers()).await;
    for frames in ["0", "257"] {
        let output = opi(&["--hub", &url, "stack", "--max-frames", frames], &[]);
        assert_eq!(code(&output), Some(2), "{output:?}");
        assert!(stderr(&output).contains("1..=256"), "{output:?}");
    }
    assert_eq!(methods(&seen), Vec::<String>::new());
    let missing = dir.path().join("missing.elf");
    let missing = missing.to_str().unwrap();
    let output = opi(&["--hub", &url, "stack", "--elf", missing], &[]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert!(stderr(&output).contains("missing.elf"), "{output:?}");
    let sent = methods(&seen);
    assert!(
        !sent.iter().any(|method| method.starts_with("debug.")),
        "{sent:?}"
    );
}

// Load needs control another client holds, the walk needs none
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_under_another_clients_control_exits_6_and_a_walk_still_answers() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    let holder = client(&url, "gdb-user").await;
    let (session, _) = holder
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    session.halt(None).await.unwrap();
    let elf = elf_file(dir.path());
    let output = opi_at(&url, &["--json", "stack", "--elf", elf.to_str().unwrap()]).await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "no_controller");
    let loads = |line: &String| line.starts_with("load_debug_info");
    assert!(!log_lines(&log).iter().any(loads), "{:?}", log_lines(&log));
    let output = opi_at(&url, &["--json", "stack"]).await;
    assert_eq!(document(&output)["error"]["reason"], "no_debug_info");

    session
        .load_debug_info(b"\x7fELF\x01\x01\x01\x00")
        .await
        .unwrap();
    let output = opi_at(&url, &["--json", "stack"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let watcher = client(&url, "watcher").await;
    assert_eq!(
        controller(&watcher, session.id()).await.as_deref(),
        Some("gdb-user")
    );
    watcher.close().await;
    holder.close().await;
    hub.shutdown().await;
}

// Failed load ends the command, no walk follows it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_load_ends_the_command_without_a_walk() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;
    let junk = dir.path().join("junk.elf");
    std::fs::write(&junk, b"not an ELF").unwrap();
    let output = opi_at(&url, &["--json", "stack", "--elf", junk.to_str().unwrap()]).await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    let refused = document(&output);
    assert_eq!(
        refused["error"]["reason"], "invalid_debug_info",
        "{refused}"
    );
    let watcher = client(&url, "watcher").await;
    assert_eq!(controller(&watcher, id).await, None, "control given back");
    watcher.close().await;
    hub.shutdown().await;
}
