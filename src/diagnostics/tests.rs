//! Report gather, cap and save

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

use opi_protocol::{HUB_LOG_FILE, HUB_LOG_ROLLED_FILE, SESSION_FILE_FORMAT, SESSIONS_DIR};
use serde_json::{Value, json};

use super::{Inputs, Missing, NotCollected, gather, hub_version, save};
use crate::output::Failure;

#[path = "../../tests/common/report.rs"]
mod report;

use report::count;

/// Fixed create time of every fixture (Unix ms)
const NOW: u64 = 1_800_000_000_000;
const HOUR: u64 = 3_600_000;
/// hub-form session file names, session A sorts before session B
const SESSION_A: &str = "1799990000000-sess-000000000000000000000000000000a1.jsonl";
const SESSION_A_ROLLED: &str = "1799990000000-sess-000000000000000000000000000000a1.jsonl.1";
const SESSION_B: &str = "1799990000000-sess-000000000000000000000000000000a2.jsonl";
/// opi-hub version wait in tests (no hub program runs past it)
const WAIT: Duration = Duration::from_secs(5);
/// Kill overrun bound, guards a hang (the program sleeps 30 s)
#[cfg(unix)]
const HANG_BOUND: Duration = Duration::from_secs(10);
/// Largest crash record file read (8 MiB), pins the reader bound
const RECORD_LIMIT: usize = 8 * 1024 * 1024;
/// Report keys in written order
const KEYS: [&str; 8] = [
    "format",
    "created_ms",
    "versions",
    "os",
    "session",
    "crash_records",
    "error_codes",
    "not_collected",
];
/// Error entry keys a report may hold
const ENTRY_KEYS: [&str; 6] = [
    "time_ms",
    "method",
    "phase",
    "code",
    "target_state_uncertain",
    "action",
];

/// Held while a test writes a program or starts one
///
/// A program file open for writing in a child another test forks
/// cannot run (text file busy)
static SPAWN: Mutex<()> = Mutex::new(());

fn spawn_lock() -> MutexGuard<'static, ()> {
    SPAWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn session_id(n: u8) -> String {
    format!("sess-{:032x}", u128::from(n) + 0xa0)
}

fn target(name: &str) -> Value {
    json!({"probe_rs_target": name, "transport": "swd", "provenance": "builtin"})
}

fn probe(serial: &str) -> Value {
    json!({"selector": format!("0483:374b:{serial}"), "serial": serial, "kind": "stlink",
           "connection_state": "connected"})
}

fn line(method: &str, params: Value) -> String {
    let mut value = json!({"jsonrpc": "2.0", "method": method});
    value["params"] = params;
    value.to_string()
}

/// State line naming the session target and probe
fn state(session: u8, target_name: &str, serial: &str) -> String {
    let id = session_id(session);
    line(
        "session.state_changed",
        json!({"event_seq": 1, "time_ms": NOW - 5 * HOUR, "session_id": id,
               "status": {"session_id": id, "run_state": "halted", "controller": null,
                          "target": target(target_name), "probe": probe(serial), "target_epoch": 1,
                          "stop_reason": null, "detached_reason": null}}),
    )
}

/// Segment header with a target
fn header(session: u8, target_name: &str, serial: &str) -> String {
    line(
        "log.segment",
        json!({"session_id": session_id(session), "first_event_seq": 1, "values": true,
               "target": target(target_name), "probe": probe(serial)}),
    )
}

/// Segment header of `format` with no target and no `first_event_seq`
fn header_without_target(session: u8, format: u64) -> String {
    line(
        "log.segment",
        json!({"session_id": session_id(session), "values": true, "format": format}),
    )
}

/// Line with `format` set in its params
fn with_format(text: &str, format: u64) -> String {
    let mut value: Value = serde_json::from_str(text).unwrap();
    value["params"]["format"] = format.into();
    value.to_string()
}

fn newer_format() -> u64 {
    u64::from(SESSION_FILE_FORMAT) + 1
}

/// Operation line, error members as given
fn operation(session: u8, time_ms: Option<u64>, phase: &str, error: Option<Value>) -> String {
    operation_of("flash.program", session, time_ms, phase, error)
}

/// Operation line of kind, error members as given
fn operation_of(
    kind: &str,
    session: u8,
    time_ms: Option<u64>,
    phase: &str,
    error: Option<Value>,
) -> String {
    let mut params = json!({"event_seq": 2, "session_id": session_id(session),
                            "operation": {"operation_id": 7, "kind": kind}, "phase": phase});
    if let Some(time_ms) = time_ms {
        params["time_ms"] = time_ms.into();
    }
    if let Some(error) = error {
        params["error"] = error;
    }
    line("session.operation", params)
}

fn failed(session: u8, time_ms: u64) -> String {
    operation(
        session,
        Some(time_ms),
        "result",
        Some(json!({"code": "flash_failed"})),
    )
}

/// Write `bytes` to `path`, last write at `written_ms`
fn write_file(path: &Path, bytes: &[u8], written_ms: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(written_ms))
        .unwrap();
}

/// Write file of lines, last write at `written_ms`
fn write_lines(path: &Path, lines: &[String], written_ms: u64) {
    let mut text = lines.join("\n");
    text.push('\n');
    write_file(path, text.as_bytes(), written_ms);
}

fn sessions_dir(log: &Path) -> PathBuf {
    log.join(SESSIONS_DIR)
}

/// Session file in the window (last write an hour ago)
fn session_file(log: &Path, name: &str, lines: &[String]) {
    write_lines(&sessions_dir(log).join(name), lines, NOW - HOUR);
}

fn record(program: &str, version: &str, time: &str, message: &str) -> Value {
    json!({"format": 1, "program": program, "version": version, "time": time, "pid": 42,
           "thread": "main", "message": message, "site": null, "frames": [], "modules": [],
           "cut": {"message_bytes": 0, "frames": 0}})
}

fn record_file(log: &Path, name: &str, value: &Value, written_ms: u64) {
    crash_file(log, name, &serde_json::to_vec(value).unwrap(), written_ms);
}

fn crash_file(log: &Path, name: &str, bytes: &[u8], written_ms: u64) {
    let path = opi_crash::diagnostics_dir(log).join(name);
    write_file(&path, bytes, written_ms);
}

struct Gathered {
    text: String,
    report: Value,
    not_collected: Vec<NotCollected>,
}

fn gather_with(log: Option<&Path>, hub: Option<&Path>, max_bytes: usize) -> Gathered {
    let (bytes, not_collected) = gather(&Inputs {
        log_dir: log,
        hub,
        now_ms: NOW,
        max_bytes,
        hub_wait: WAIT,
    });
    let text = String::from_utf8(bytes).unwrap();
    let report = serde_json::from_str(&text).unwrap();
    Gathered {
        text,
        report,
        not_collected,
    }
}

fn gather_log(log: &Path) -> Gathered {
    gather_with(Some(log), None, usize::MAX)
}

fn entries(report: &Value) -> &Vec<Value> {
    report["error_codes"].as_array().unwrap()
}

fn shown_times(report: &Value) -> Vec<&str> {
    report["crash_records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["time"].as_str().unwrap())
        .collect()
}

fn check_keys(gathered: &Gathered) {
    let keys: Vec<&String> = gathered.report.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), KEYS.len(), "{keys:?}");
    // Value sorts its keys, so order is read on the raw text
    let at: Vec<usize> = KEYS
        .iter()
        .map(|key| {
            gathered
                .text
                .find(&format!("\n  \"{key}\": "))
                .unwrap_or_else(|| panic!("{key} missing:\n{}", gathered.text))
        })
        .collect();
    assert!(at.windows(2).all(|pair| pair[0] < pair[1]), "{at:?}");
    assert_eq!(gathered.report["format"], 1);
    assert_eq!(gathered.report["created_ms"], NOW);
}

// Words deserialize as the enum, in table order, the fixed four first
fn check_words(gathered: &Gathered) {
    let words: Vec<Missing> = gathered.report["not_collected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| serde_json::from_value(entry["word"].clone()).unwrap())
        .collect();
    assert_eq!(
        words[..4],
        [
            Missing::HubLog,
            Missing::SessionText,
            Missing::UsbDriver,
            Missing::AttachFault
        ]
    );
    assert!(words.windows(2).all(|pair| pair[0] < pair[1]), "{words:?}");
    assert_eq!(count(&gathered.report, "usb_driver"), Some(1));
    assert_eq!(count(&gathered.report, "attach_fault"), Some(1));
    let returned: Vec<Missing> = gathered
        .not_collected
        .iter()
        .map(|entry| entry.word)
        .collect();
    assert_eq!(returned, words);
}

#[test]
fn a_report_has_every_key_in_order_and_words_of_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    session_file(
        log,
        SESSION_A,
        &[state(1, "T1", "S1"), failed(1, NOW - 2 * HOUR)],
    );
    record_file(
        log,
        "r.json",
        &record("opi", "0.1.0", "2026-11-16T10:00:00.000Z", "m"),
        NOW - HOUR,
    );
    fs::write(log.join(HUB_LOG_FILE), "x\n").unwrap();
    let gathered = gather_log(log);
    check_keys(&gathered);
    check_words(&gathered);
    let report = &gathered.report;
    assert_eq!(report["versions"]["opi"], env!("CARGO_PKG_VERSION"));
    assert!(report["versions"]["opi_mcp"].is_null());
    assert_eq!(count(report, "opi_mcp_version"), Some(1));
    assert_eq!(count(report, "hub_log"), Some(1));
    assert_eq!(count(report, "session_text"), Some(1));
    assert_eq!(report["session"]["session_id"], session_id(1));
    assert_eq!(shown_times(report), ["2026-11-16T10:00:00.000Z"]);
}

#[test]
fn the_rolled_hub_log_counts_beside_the_live_one() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    fs::write(log.join(HUB_LOG_ROLLED_FILE), "y\n").unwrap();
    assert_eq!(count(&gather_log(log).report, "hub_log"), Some(1));
    fs::write(log.join(HUB_LOG_FILE), "x\n").unwrap();
    assert_eq!(count(&gather_log(log).report, "hub_log"), Some(2));
}

#[test]
fn no_log_folder_gives_nulls_and_their_words_with_no_key_left_out() {
    let gathered = gather_with(None, None, usize::MAX);
    check_keys(&gathered);
    check_words(&gathered);
    let report = &gathered.report;
    assert!(report["session"].is_null());
    assert_eq!(report["crash_records"], json!([]));
    assert_eq!(report["error_codes"], json!([]));
    assert!(report["versions"]["opi_hub"].is_null());
    for (word, expected) in [
        ("hub_log", 0),
        ("session_text", 0),
        ("session", 1),
        ("opi_mcp_version", 1),
        ("opi_hub_version", 1),
        ("crash_records", 1),
        ("error_codes", 1),
    ] {
        assert_eq!(count(report, word), Some(expected), "{word}");
    }
}

#[test]
fn an_unreadable_crash_folder_shows_no_record_and_counts_one() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    // A file where the crash folder should be
    fs::write(opi_crash::diagnostics_dir(log), "not a folder").unwrap();
    let report = gather_log(log).report;
    assert_eq!(report["crash_records"], json!([]));
    assert_eq!(count(&report, "crash_records"), Some(1));
}

#[test]
fn an_unreadable_sessions_folder_counts_one_under_error_codes() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    fs::write(sessions_dir(log), "not a folder").unwrap();
    let report = gather_log(log).report;
    assert_eq!(report["error_codes"], json!([]));
    assert_eq!(count(&report, "error_codes"), Some(1));
}

#[test]
fn a_log_folder_with_no_crash_or_session_folder_counts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let report = gather_log(dir.path()).report;
    assert_eq!(report["crash_records"], json!([]));
    assert_eq!(count(&report, "crash_records"), None, "{report}");
    assert_eq!(count(&report, "error_codes"), None, "{report}");
}

// A link to nothing beside a readable file of its session
#[cfg(unix)]
#[test]
fn a_session_file_that_cannot_be_opened_counts_one_under_error_codes() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    session_file(
        log,
        SESSION_A,
        &[state(1, "T1", "S1"), failed(1, NOW - 2 * HOUR)],
    );
    std::os::unix::fs::symlink(
        log.join("nothing"),
        sessions_dir(log).join(SESSION_A_ROLLED),
    )
    .unwrap();
    let report = gather_log(log).report;
    assert_eq!(count(&report, "error_codes"), Some(1), "{report}");
    assert_eq!(count(&report, "session_text"), Some(1));
    assert_eq!(entries(&report).len(), 1);
}

// A folder named as a session file: opens and fails the read on Unix,
// fails the open on Windows
#[test]
fn a_session_entry_that_is_a_folder_counts_one_under_error_codes() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    session_file(
        log,
        SESSION_A,
        &[state(1, "T1", "S1"), failed(1, NOW - 2 * HOUR)],
    );
    fs::create_dir(sessions_dir(log).join(SESSION_A_ROLLED)).unwrap();
    let report = gather_log(log).report;
    assert_eq!(count(&report, "error_codes"), Some(1), "{report}");
    let opened = if cfg!(windows) { 1 } else { 2 };
    assert_eq!(count(&report, "session_text"), Some(opened));
    assert_eq!(entries(&report).len(), 1);
}

#[test]
fn a_missing_hub_program_gives_null_and_its_word() {
    let _spawn = spawn_lock();
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("opi-hub");
    assert_eq!(hub_version(&missing, WAIT), None);
    let report = gather_with(None, Some(&missing), usize::MAX).report;
    assert!(report["versions"]["opi_hub"].is_null());
    assert_eq!(count(&report, "opi_hub_version"), Some(1));
}

#[test]
fn no_serial_selector_detail_holder_candidate_or_path_reaches_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let mut header_line: Value = serde_json::from_str(&header(1, "T1", "SERIALMARK")).unwrap();
    header_line["params"]["path"] = "/srv/PATHMARK".into();
    let error = json!({"code": "flash_failed", "detail": "DETAILMARK", "probe": "SERIALMARK",
                       "holder": {"role": "controller", "connection_id": 3, "client_id": "HOLDERMARK"},
                       "candidates": ["CANDMARK"], "file": "/srv/PATHMARK",
                       "target_state_uncertain": true, "action": "replug_probe"});
    let mut failure: Value =
        serde_json::from_str(&operation(1, Some(NOW - 2 * HOUR), "result", Some(error))).unwrap();
    failure["params"]["summary"] = json!({"register": "/srv/PATHMARK", "value": 77});
    failure["params"]["origin"] = json!({"connection_id": 3, "client_id": "HOLDERMARK"});
    session_file(
        log,
        SESSION_A,
        &[
            header_line.to_string(),
            state(1, "T1", "SERIALMARK"),
            failure.to_string(),
        ],
    );
    let gathered = gather_log(log);
    for marker in [
        "SERIALMARK",
        "DETAILMARK",
        "HOLDERMARK",
        "CANDMARK",
        "PATHMARK",
    ] {
        assert!(
            !gathered.text.contains(marker),
            "{marker} in:\n{}",
            gathered.text
        );
    }
    let report = &gathered.report;
    let [entry] = entries(report).as_slice() else {
        panic!("one entry: {report}");
    };
    assert_eq!(entry["code"], "flash_failed");
    assert_eq!(entry["target_state_uncertain"], true);
    assert_eq!(entry["action"], "replug_probe");
    for key in entry.as_object().unwrap().keys() {
        assert!(ENTRY_KEYS.contains(&key.as_str()), "{key}");
    }
    assert_eq!(report["session"]["probe_kind"], "stlink");
    assert_eq!(report["session"]["target"]["probe_rs_target"], "T1");
}

#[test]
fn the_newest_failure_in_the_window_names_the_session() {
    // Newer failure in the group read first, then in the one read last
    for (newer, older) in [(SESSION_A, SESSION_B), (SESSION_B, SESSION_A)] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path();
        session_file(
            log,
            newer,
            &[state(2, "T2", "S2"), failed(2, NOW - 2 * HOUR)],
        );
        session_file(
            log,
            older,
            &[state(1, "T1", "S1"), failed(1, NOW - 3 * HOUR)],
        );
        let report = gather_log(log).report;
        assert_eq!(
            report["session"]["session_id"],
            session_id(2),
            "{newer}: {report}"
        );
        assert_eq!(report["session"]["failed_at_ms"], NOW - 2 * HOUR, "{newer}");
        assert_eq!(report["session"]["target"]["probe_rs_target"], "T2");
        assert_eq!(entries(&report).len(), 2);
        assert_eq!(
            entries(&report)[0]["time_ms"],
            NOW - 3 * HOUR,
            "oldest first"
        );
    }
}

#[test]
fn a_failure_older_than_the_window_names_no_session() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    session_file(
        log,
        SESSION_A,
        &[state(1, "T1", "S1"), failed(1, NOW - 25 * HOUR)],
    );
    let report = gather_log(log).report;
    assert!(report["session"].is_null(), "{report}");
    assert_eq!(count(&report, "session"), Some(1));
    assert_eq!(report["error_codes"], json!([]));
}

#[test]
fn an_operation_with_no_time_gives_no_entry_and_is_not_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let no_time = operation(1, None, "result", Some(json!({"code": "late"})));
    session_file(
        log,
        SESSION_A,
        &[state(1, "T1", "S1"), failed(1, NOW - 2 * HOUR), no_time],
    );
    let report = gather_log(log).report;
    assert_eq!(entries(&report).len(), 1, "{report}");
    assert_eq!(report["session"]["failed_at_ms"], NOW - 2 * HOUR);
}

#[test]
fn an_error_entry_keeps_the_operation_kind_as_sent() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let error = Some(json!({"code": "flash_failed"}));
    let known = operation_of(
        "flash.program",
        1,
        Some(NOW - 3 * HOUR),
        "result",
        error.clone(),
    );
    let later = operation_of("a.later_method", 1, Some(NOW - 2 * HOUR), "result", error);
    session_file(log, SESSION_A, &[state(1, "T1", "S1"), known, later]);
    let report = gather_log(log).report;
    let mut methods: Vec<&str> = entries(&report)
        .iter()
        .map(|entry| entry["method"].as_str().unwrap())
        .collect();
    methods.sort_unstable();
    assert_eq!(methods, ["a.later_method", "flash.program"], "{report}");
}

#[test]
fn a_refused_operation_counts_as_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let refused = operation(1, Some(NOW - 2 * HOUR), "refused", None);
    session_file(log, SESSION_A, &[state(1, "T1", "S1"), refused]);
    let report = gather_log(log).report;
    let [entry] = entries(&report).as_slice() else {
        panic!("one entry: {report}");
    };
    assert_eq!(entry["phase"], "refused");
    assert_eq!(report["session"]["failed_at_ms"], NOW - 2 * HOUR);
}

#[test]
fn a_cancelled_or_unknown_phase_with_an_error_is_no_failure() {
    for phase in ["cancelled", "exploded"] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path();
        let line = operation(
            1,
            Some(NOW - 2 * HOUR),
            phase,
            Some(json!({"code": "stopped"})),
        );
        session_file(log, SESSION_A, &[state(1, "T1", "S1"), line]);
        let report = gather_log(log).report;
        assert_eq!(report["error_codes"], json!([]), "{phase}: {report}");
        assert!(report["session"].is_null(), "{phase}");
        assert_eq!(count(&report, "session"), Some(1), "{phase}");
    }
}

#[test]
fn a_failing_session_with_no_target_names_no_session_but_keeps_its_entry() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    session_file(log, SESSION_A, &[failed(1, NOW - 2 * HOUR)]);
    let report = gather_log(log).report;
    assert!(report["session"].is_null(), "{report}");
    assert_eq!(count(&report, "session"), Some(1));
    assert_eq!(entries(&report).len(), 1);
}

#[test]
fn a_file_the_hub_does_not_name_is_not_read_as_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    session_file(
        log,
        SESSION_A,
        &[state(1, "T1", "S1"), failed(1, NOW - 3 * HOUR)],
    );
    // No start, segment 0, a refused id, each with a newer failure
    let segment_zero = format!("{SESSION_A}.0");
    let others = [
        "a.jsonl",
        segment_zero.as_str(),
        "1799990000000-sess-xyz.jsonl",
    ];
    for (session, name) in (2..).zip(others) {
        session_file(
            log,
            name,
            &[state(session, "T2", "S2"), failed(session, NOW - 2 * HOUR)],
        );
    }
    let report = gather_log(log).report;
    assert_eq!(report["session"]["session_id"], session_id(1), "{report}");
    assert_eq!(report["session"]["failed_at_ms"], NOW - 3 * HOUR);
    assert_eq!(report["session"]["target"]["probe_rs_target"], "T1");
    assert_eq!(entries(&report).len(), 1, "{report}");
}

#[test]
fn rolled_segments_are_read_by_number_then_the_live_one() {
    // Eight folders, so no folder listing order passes by chance
    for session in 1..=8 {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path();
        let live = format!("1799990000000-{}.jsonl", session_id(session));
        for segment in [10, 2, 1] {
            let rolled = format!("{live}.{segment}");
            session_file(
                log,
                &rolled,
                &[state(session, &format!("SEG{segment}"), "S1")],
            );
        }
        session_file(log, &live, &[failed(session, NOW - 2 * HOUR)]);
        let report = gather_log(log).report;
        assert_eq!(
            report["session"]["target"]["probe_rs_target"], "SEG10",
            "{report}"
        );
    }
}

#[test]
fn the_identity_comes_from_a_rolled_state_line_else_from_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let issued = operation(1, Some(NOW - 4 * HOUR), "issued", None);
    session_file(
        log,
        SESSION_A_ROLLED,
        &[state(1, "ROLLED", "S1"), issued.clone()],
    );
    session_file(
        log,
        SESSION_A,
        &[header(1, "HEADER", "S1"), failed(1, NOW - 2 * HOUR)],
    );
    let report = gather_log(log).report;
    assert_eq!(
        report["session"]["target"]["probe_rs_target"], "ROLLED",
        "{report}"
    );
    assert_eq!(count(&report, "session_text"), Some(2));

    session_file(log, SESSION_A_ROLLED, &[issued]);
    let report = gather_log(log).report;
    assert_eq!(
        report["session"]["target"]["probe_rs_target"], "HEADER",
        "{report}"
    );
    assert_eq!(report["session"]["probe_kind"], "stlink");
}

#[test]
fn a_file_only_line_other_than_the_segment_header_gives_no_identity() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    // Whole header params under the gap method
    let mut gap: Value = serde_json::from_str(&header(1, "GAP", "S1")).unwrap();
    gap["method"] = "log.gap".into();
    session_file(
        log,
        SESSION_A,
        &[gap.to_string(), failed(1, NOW - 2 * HOUR)],
    );
    let report = gather_log(log).report;
    assert!(report["session"].is_null(), "{report}");
    assert_eq!(count(&report, "session"), Some(1));
    assert_eq!(entries(&report).len(), 1);
}

#[test]
fn a_cut_last_line_and_a_junk_line_leave_the_other_lines_read() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let path = sessions_dir(log).join(SESSION_A);
    let lines = [
        state(1, "T1", "S1"),
        failed(1, NOW - 3 * HOUR),
        "{ not json".to_owned(),
        failed(1, NOW - 2 * HOUR),
    ];
    let mut bytes = (lines.join("\n") + "\n").into_bytes();
    // Last line cut inside a two-byte character
    let cut = operation(
        1,
        Some(NOW - HOUR),
        "result",
        Some(json!({"code": "flash_fäiled"})),
    );
    let inside = cut.find('ä').unwrap() + 1;
    bytes.extend_from_slice(&cut.as_bytes()[..inside]);
    write_file(&path, &bytes, NOW - HOUR);
    let report = gather_log(log).report;
    assert_eq!(entries(&report).len(), 2, "{report}");
    assert_eq!(report["session"]["failed_at_ms"], NOW - 2 * HOUR);
    assert_eq!(count(&report, "error_codes"), None);
}

#[test]
fn a_group_last_written_before_the_window_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let old = sessions_dir(log).join(SESSION_A);
    write_lines(
        &old,
        &[state(1, "T1", "S1"), failed(1, NOW - 2 * HOUR)],
        NOW - 25 * HOUR,
    );
    session_file(log, SESSION_B, &[state(2, "T2", "S2")]);
    let report = gather_log(log).report;
    assert_eq!(report["error_codes"], json!([]), "{report}");
    assert!(report["session"].is_null());
    assert_eq!(count(&report, "session_text"), Some(1));
}

#[test]
fn a_group_last_written_at_the_window_start_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    write_lines(
        &sessions_dir(log).join(SESSION_A),
        &[state(1, "T1", "S1"), failed(1, NOW - 2 * HOUR)],
        NOW - 24 * HOUR,
    );
    let report = gather_log(log).report;
    assert_eq!(count(&report, "session_text"), Some(1), "{report}");
    assert_eq!(entries(&report).len(), 1);
    assert_eq!(report["session"]["session_id"], session_id(1));
}

#[test]
fn crash_records_show_the_window_and_the_newest_and_count_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let old = "2026-11-10T00:00:00.000Z";
    let old_mcp = "2026-11-11T00:00:00.000Z";
    let recent_mcp = "2026-11-14T00:00:00.000Z";
    let newest = "2026-11-15T00:00:00.000Z";
    record_file(
        log,
        "1.json",
        &record("opi", "0.1.0", old, "m"),
        NOW - 48 * HOUR,
    );
    record_file(
        log,
        "2.json",
        &record("opi-mcp", "0.9.0", old_mcp, "m"),
        NOW - 30 * HOUR,
    );
    record_file(
        log,
        "3.json",
        &record("opi-mcp", "1.0.0", recent_mcp, "m"),
        NOW - HOUR,
    );
    // Newest by time, last written before the window
    record_file(
        log,
        "4.json",
        &record("opi-hub", "0.2.0", newest, "m"),
        NOW - 26 * HOUR,
    );
    record_file(log, "5.json", &json!({"hello": 1}), NOW - HOUR);
    let mut format_two = record("opi-mcp", "2.0.0", "2026-11-16T00:00:00.000Z", "m");
    format_two["format"] = 2.into();
    record_file(log, "6.json", &format_two, NOW - HOUR);
    let report = gather_log(log).report;
    assert_eq!(shown_times(&report), [recent_mcp, newest], "{report}");
    assert_eq!(count(&report, "older_crash_records"), Some(2));
    assert_eq!(count(&report, "crash_records"), Some(2));
    assert_eq!(
        report["versions"]["opi_mcp"],
        json!({"version": "1.0.0", "time": recent_mcp})
    );
    assert_eq!(count(&report, "opi_mcp_version"), None);
}

// Record padded with trailing spaces to the given file size
fn padded_record_file(log: &Path, name: &str, time: &str, size: usize) {
    let mut bytes = serde_json::to_vec(&record("opi", "0.1.0", time, "m")).unwrap();
    bytes.resize(size, b' ');
    crash_file(log, name, &bytes, NOW - HOUR);
}

#[test]
fn a_crash_record_file_of_8_mib_is_read_and_one_byte_more_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    let fits = "2026-11-15T00:00:00.000Z";
    padded_record_file(log, "fits.json", fits, RECORD_LIMIT);
    padded_record_file(
        log,
        "over.json",
        "2026-11-16T00:00:00.000Z",
        RECORD_LIMIT + 1,
    );
    let report = gather_log(log).report;
    assert_eq!(shown_times(&report), [fits], "{report}");
    assert_eq!(count(&report, "crash_records"), Some(1));
}

// Three big records and three error codes, names against time order
fn capped_fixture(log: &Path) {
    let big = "x".repeat(2000);
    for (name, time) in [
        ("c.json", "2026-11-14T00:00:00.000Z"),
        ("a.json", "2026-11-16T00:00:00.000Z"),
        ("b.json", "2026-11-15T00:00:00.000Z"),
    ] {
        record_file(log, name, &record("opi", "0.1.0", time, &big), NOW - HOUR);
    }
    session_file(
        log,
        SESSION_A,
        &[
            state(1, "T1", "S1"),
            failed(1, NOW - 4 * HOUR),
            failed(1, NOW - 3 * HOUR),
            failed(1, NOW - 2 * HOUR),
        ],
    );
}

#[test]
fn the_cap_drops_oldest_records_first_then_oldest_error_codes() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    capped_fixture(log);
    let whole = gather_log(log);
    assert_eq!(shown_times(&whole.report).len(), 3);
    assert_eq!(count(&whole.report, "older_crash_records"), None);

    // One byte over: one record goes, codes stay
    let max = whole.text.len() - 1;
    let gathered = gather_with(Some(log), None, max);
    assert!(gathered.text.len() <= max);
    assert_eq!(
        shown_times(&gathered.report),
        ["2026-11-15T00:00:00.000Z", "2026-11-16T00:00:00.000Z"]
    );
    assert_eq!(count(&gathered.report, "older_crash_records"), Some(1));
    assert_eq!(entries(&gathered.report).len(), 3);
    assert_eq!(count(&gathered.report, "older_error_codes"), None);

    // Cannot fit: all but the newest record and code go
    let least = gather_with(Some(log), None, 1);
    assert_eq!(shown_times(&least.report), ["2026-11-16T00:00:00.000Z"]);
    let [entry] = entries(&least.report).as_slice() else {
        panic!("one entry: {}", least.report);
    };
    assert_eq!(entry["time_ms"], NOW - 2 * HOUR);
    assert_eq!(count(&least.report, "older_crash_records"), Some(2));
    assert_eq!(count(&least.report, "older_error_codes"), Some(2));
    assert!(least.report["session"].is_object());

    // Cap equal to that least report fits it exactly
    let max = least.text.len();
    let gathered = gather_with(Some(log), None, max);
    assert!(
        gathered.text.len() <= max,
        "{} > {max}",
        gathered.text.len()
    );
    assert_eq!(gathered.text, least.text);
}

#[test]
fn a_cap_equal_to_the_whole_report_keeps_it_whole() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path();
    capped_fixture(log);
    let whole = gather_log(log);
    let gathered = gather_with(Some(log), None, whole.text.len());
    assert_eq!(gathered.text, whole.text);
    assert_eq!(shown_times(&gathered.report).len(), 3);
    assert_eq!(entries(&gathered.report).len(), 3);
    assert_eq!(count(&gathered.report, "older_crash_records"), None);
    assert_eq!(count(&gathered.report, "older_error_codes"), None);
}

#[test]
fn save_on_no_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.json");
    let failure = save(&file, b"{}\n", Err(Failure::not_confirmed())).unwrap_err();
    assert_eq!(failure.name(), "not_confirmed");
    assert!(!file.exists());
}

#[test]
fn save_on_yes_writes_the_bytes_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.json");
    save(&file, b"{\"a\": 1}\n", Ok(())).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"{\"a\": 1}\n");
    #[cfg(unix)]
    {
        let mode = opi_crash::test_support::mode(&file).unwrap();
        assert_eq!(mode, 0o600, "{mode:o}");
    }
}

#[test]
fn save_leaves_a_file_made_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.json");
    fs::write(&file, "kept").unwrap();
    let failure = save(&file, b"{}\n", Ok(())).unwrap_err();
    assert_eq!(failure.name(), "output_exists");
    assert_eq!(fs::read(&file).unwrap(), b"kept");
}

#[cfg(unix)]
fn script(dir: &Path, lines: &[&str]) -> PathBuf {
    let path = dir.join("opi-hub");
    fs::write(&path, format!("#!/bin/sh\n{}\n", lines.join("\n"))).unwrap();
    opi_crash::test_support::set_mode(&path, 0o755).unwrap();
    path
}

// Batch file with echo off, else commands join the printed lines
#[cfg(windows)]
fn script(dir: &Path, lines: &[&str]) -> PathBuf {
    let path = dir.join("opi-hub.cmd");
    fs::write(&path, format!("@echo off\r\n{}\r\n", lines.join("\r\n"))).unwrap();
    path
}

#[test]
fn hub_version_reads_the_lines_a_program_prints() {
    let _spawn = spawn_lock();
    let dir = tempfile::tempdir().unwrap();
    let program = script(dir.path(), &["echo opi-hub 9.9.9", "echo protocol 4"]);
    assert_eq!(
        hub_version(&program, WAIT),
        Some(vec!["opi-hub 9.9.9".to_owned(), "protocol 4".to_owned()])
    );
    let failing = script(dir.path(), &["echo opi-hub 9.9.9", "exit 3"]);
    assert_eq!(hub_version(&failing, WAIT), None);
}

#[cfg(unix)]
#[test]
fn hub_version_kills_a_program_that_runs_past_its_wait() {
    let _spawn = spawn_lock();
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let pid_line = format!("echo $$ > '{}'", pid_file.display());
    let program = script(dir.path(), &[&pid_line, "exec sleep 30"]);
    let wait = Duration::from_millis(500);
    let started = std::time::Instant::now();
    assert_eq!(hub_version(&program, wait), None);
    assert!(
        started.elapsed() < wait + HANG_BOUND,
        "{:?}",
        started.elapsed()
    );
    let pid = fs::read_to_string(&pid_file).unwrap();
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!alive.success(), "pid {} still runs", pid.trim());
}

// Spin loop is cmd itself, no second process
// Lost kill hangs in the reap, so an outer time bound fails it
#[cfg(windows)]
#[test]
fn hub_version_kills_a_batch_file_that_runs_past_its_wait() {
    let _spawn = spawn_lock();
    let dir = tempfile::tempdir().unwrap();
    let program = script(dir.path(), &[":spin", "goto spin"]);
    assert_eq!(hub_version(&program, Duration::from_millis(500)), None);
}

#[test]
fn a_newer_format_file_counts_under_its_word_and_the_other_file_is_still_read() {
    for (format, counted) in [
        (newer_format(), Some(1)),
        (SESSION_FILE_FORMAT.into(), None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path();
        session_file(log, SESSION_A, &[header_without_target(1, format)]);
        session_file(
            log,
            SESSION_B,
            &[state(2, "T2", "S2"), failed(2, NOW - 2 * HOUR)],
        );
        let report = gather_log(log).report;
        assert_eq!(
            count(&report, "newer_session_format"),
            counted,
            "{format}: {report}"
        );
        assert_eq!(entries(&report).len(), 1, "{report}");
        assert_eq!(report["session"]["session_id"], session_id(2), "{report}");
    }
}

#[test]
fn a_newer_format_counts_once_per_file_in_the_window_and_only_on_a_header() {
    let newer = newer_format();
    let cases = [
        (
            "two newer headers",
            vec![
                header_without_target(1, newer),
                header_without_target(1, newer),
            ],
            NOW - HOUR,
            Some(1),
        ),
        (
            "newer header with a target",
            vec![with_format(&header(1, "T1", "S1"), newer)],
            NOW - HOUR,
            Some(1),
        ),
        (
            "before the window",
            vec![header_without_target(1, newer)],
            NOW - 25 * HOUR,
            None,
        ),
        (
            "operation line",
            vec![with_format(&failed(1, NOW - 2 * HOUR), newer)],
            NOW - HOUR,
            None,
        ),
    ];
    for (case, lines, written, counted) in cases {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path();
        write_lines(&sessions_dir(log).join(SESSION_A), &lines, written);
        let report = gather_log(log).report;
        assert_eq!(
            count(&report, "newer_session_format"),
            counted,
            "{case}: {report}"
        );
    }
}
