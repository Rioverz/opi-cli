//! opi semihosting and opi session attach --semihosting
//!
//! Real hub: the scripted worker's semihosting-console scenario (stdout "WRITE0 text\nok" then
//! "to stdout\n", stderr "to stderr\n", three calls OPI does not serve, then a success exit).
//! Stub hub: error exits, a lost count, ends and answers the scripted worker never gives.

mod common;

use std::io::Read;
use std::process::{Child, Output};
use std::sync::Arc;
use std::time::Duration;

use common::hub::{
    RTT_STOP_CAUSE, Requests, STUB_SESSION, TARGET, accepted, close_stopping, code, hub_stopping,
    methods, next_tls, opi_at, params_of, pin, polling_hub, recording_hub, requested, scripted_hub,
    session_detached, stderr, stdout, tls_listener, unanswered, unknown_session, url_of,
};
use common::{
    SIGNAL_MARGIN, document, ended_within, interrupt, last_document, opi_command, own_process_group,
};
use serde_json::{Value, json};

// Scripted console text by stream, in the order the firmware wrote it
const CONSOLE_STDOUT: &str = "WRITE0 text\nokto stdout\n";
const CONSOLE_STDERR: &str = "to stderr\n";
// Calls of the console scenario OPI does not serve
const CONSOLE_UNSUPPORTED: u64 = 3;
// Notes carry opi-cli's note prefix
const UNSUPPORTED_NOTE: &str = "opi: note: the firmware made 3 calls OPI does not serve";
const EXIT_SUCCESS: &str = "firmware exited: success";
// Hint for a session attached without semihosting, written out whole
const OFF_HINT: &str = "; semihosting is set when a session starts: opi session detach (this ends \
                        the session for every client), then opi session attach --semihosting, \
                        then opi debug reset";
// An attach on a probe that already has a session is refused with this reason, flag or not
const IN_SESSION: &str = "reason probe_in_session";
// Exit codes: the hub's, uncertain, usage, cancelled and the new row 12
const HUB: i32 = 3;
const UNCERTAIN: i32 = 9;
const USAGE: i32 = 2;
const CANCELLED: i32 = 10;
const FIRMWARE_FAILED: i32 = 12;
// A run that never ends is a failure, not a hung test
const RUN_BOUND: Duration = Duration::from_mins(1);
// SYS_EXIT reasons (ARM semihosting ADP_Stopped_* codes). The engine sends a success with no
// reason, an exit status only with ApplicationExit, and a subcode only without an exit status
const ADP_STOPPED_APPLICATION_EXIT: u32 = 0x20026;
const ADP_STOPPED_RUN_TIME_ERROR_UNKNOWN: u32 = 0x20023;
// Idle time every semihosting read sends
const READ_IDLE_MS: u64 = 50;
// One line of stub text and the cursor after it
const TICK: &str = "tick 0\n";
const TICK_NEXT: u64 = 7;
// Stub text that fills a pipe fast
const FLOOD_BYTES: usize = 4096;
// Note of a read that got no answer in time
const SLOW_READ: &str =
    "a semihosting read got no answer in time; reading again from the same byte";
// One slow read (the read client bound) plus margin
const SLOW_READ_BOUND: Duration = Duration::from_secs(45);

/// opi on the hub, failing when it does not end within `RUN_BOUND`
async fn bounded(url: &str, words: &[&str]) -> Output {
    tokio::time::timeout(RUN_BOUND, opi_at(url, words))
        .await
        .unwrap_or_else(|_| panic!("opi {words:?} did not end in {RUN_BOUND:?}"))
}

/// Attach through opi, with or without --semihosting; the session id
///
/// The attach leaves the core running. No run is sent here: one that arrives after the scripted
/// program's exit would start the program again
async fn attached(url: &str, semihosting: bool) -> String {
    let mut words = vec!["--json", "session", "attach", "--target", TARGET];
    if semihosting {
        words.push("--semihosting");
    }
    let output = opi_at(url, &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    document(&output)["result"]["status"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Lines of stderr equal to line
fn count_lines(text: &str, line: &str) -> usize {
    text.lines().filter(|seen| *seen == line).count()
}

/// Position of the first stderr line that starts with prefix
fn line_at(text: &str, prefix: &str) -> usize {
    text.lines()
        .position(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line {prefix:?} in {text:?}"))
}

/// One semihosting.read result of the stub hub
fn read_answer(text: &str, stream: &str, next: u64, lost: u64, exit: Option<Value>) -> Value {
    let mut result = json!({"text": text, "stream": stream, "next": next, "lost": lost,
        "unsupported": 0, "stopped": "idle"});
    if let Some(exit) = exit {
        result["exit"] = exit;
    }
    json!({"result": result})
}

/// A success exit as the engine sends it: no reason
fn success() -> Value {
    json!({"success": true})
}

/// A read answer after the firmware exited: the exit is the session's state, so it comes on
/// every reply. `stopped` as the hub gives it: epoch when the next text is of the other stream,
/// bytes at `max_bytes`, timeout when a read with no wait found no more
fn exited(text: &str, stream: &str, next: u64, stopped: &str) -> Value {
    let mut answer = read_answer(text, stream, next, 0, Some(success()));
    answer["result"]["stopped"] = json!(stopped);
    answer
}

/// Stub hub answering semihosting.read in turn (the last answer stays)
async fn stub(answers: Vec<Value>) -> String {
    scripted_hub(
        true,
        answers
            .into_iter()
            .map(|answer| ("semihosting.read", answer))
            .collect(),
    )
    .await
}

/// One line of stub text, then the read answered as given
async fn tick_then(answer: Value) -> String {
    stub(vec![
        read_answer(TICK, "stdout", TICK_NEXT, 0, None),
        answer,
    ])
    .await
}

/// opi semihosting of the stub session, --json or not
async fn stub_run(url: &str, json: bool) -> Output {
    let mut words = vec!["semihosting", "--session", STUB_SESSION];
    if json {
        words.insert(0, "--json");
    }
    bounded(url, &words).await
}

/// Final document of an end without a firmware verdict, as error data
fn ended_data(id: &Value, stdout_bytes: u64, next: &Value, ended: &str) -> Value {
    json!({"session_id": id, "lost": 0, "unsupported": 0,
        "bytes": {"stdout": stdout_bytes, "stderr": 0}, "next": next, "ended": ended})
}

/// The one document on stdout of an end without a verdict, and its end line on stderr
fn assert_ended(output: &Output, name: &str, data: &Value) {
    let found = document(output);
    assert_eq!(found["ok"], false, "{found}");
    assert_eq!(found["error"]["name"], name, "{found}");
    assert_eq!(&found["error"]["data"], data, "{found}");
    let err = stderr(output);
    assert_eq!(
        count_lines(&err, &format!("semihosting ended: {name}")),
        1,
        "{err}"
    );
}

/// opi semihosting spawned in its own process group, so a Ctrl-C reaches it
fn spawned(url: &str, words: &[&str]) -> (Child, tempfile::TempDir) {
    let mut args = vec!["--hub", url];
    args.extend_from_slice(words);
    let (mut command, data) = opi_command(&args);
    own_process_group(&mut command);
    (command.spawn().unwrap(), data)
}

/// Exit, stdout and stderr of a spawned run that ended
fn taken(child: &mut Child, exit: Option<i32>) -> (Option<i32>, String, String) {
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    (exit, out, err)
}

/// A --json run held at the count-th request of method, then sent signal
async fn signalled_at(
    answers: Vec<(&'static str, Value)>,
    words: &[&str],
    method: &str,
    signal: fn(&Child),
) -> (Option<i32>, String, String) {
    let (url, requests) = recording_hub(true, answers).await;
    let mut args = vec!["--json", "semihosting"];
    args.extend_from_slice(words);
    let (mut child, _data) = spawned(&url, &args);
    requested(&requests, method, 1).await;
    signal(&child);
    let exit = ended_within(&mut child, SIGNAL_MARGIN, "opi semihosting").await;
    taken(&mut child, exit)
}

/// Exit 10 with the interrupted document and its stderr line
fn assert_interrupted(ended: &(Option<i32>, String, String), id: &Value) {
    let (exit, out, err) = ended;
    assert_eq!(*exit, Some(CANCELLED), "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 1, "stdout is not one document: {out}");
    let found: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(found["ok"], false, "{found}");
    assert_eq!(found["error"]["name"], "interrupted", "{found}");
    assert_eq!(
        found["error"]["data"],
        ended_data(id, 0, &Value::Null, "interrupted"),
        "{found}"
    );
    assert_eq!(
        count_lines(err, "semihosting ended: interrupted"),
        1,
        "{err}"
    );
}

// Console text goes to its own stream; a success exit ends with 0
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_text_goes_to_its_own_stream_and_a_success_exit_ends_with_0() {
    let hub = polling_hub(&["semihosting-console"]).await;
    let url = url_of(&hub);
    let id = attached(&url, true).await;

    let output = bounded(&url, &["semihosting", "--session", &id]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), CONSOLE_STDOUT, "{output:?}");
    let err = stderr(&output);
    // The hub sends its call total with whichever read follows the calls, so the note may
    // come before the text of that read
    assert_eq!(count_lines(&err, CONSOLE_STDERR.trim_end()), 1, "{err}");
    // The exit line comes last, after the text
    assert_eq!(err.lines().last(), Some(EXIT_SUCCESS), "{err}");
    assert!(
        line_at(&err, "to stderr") < line_at(&err, EXIT_SUCCESS),
        "{err}"
    );
    hub.shutdown().await;
}

// An unsupported call is one note, and the command reads on to the exit
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_opi_does_not_serve_give_one_note_and_the_reading_goes_on() {
    let hub = polling_hub(&["semihosting-console"]).await;
    let url = url_of(&hub);
    let id = attached(&url, true).await;

    let output = bounded(&url, &["semihosting", "--session", &id]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let err = stderr(&output);
    assert_eq!(count_lines(&err, UNSUPPORTED_NOTE), 1, "{err}");
    assert!(
        line_at(&err, UNSUPPORTED_NOTE) < line_at(&err, EXIT_SUCCESS),
        "{err}"
    );
    hub.shutdown().await;
}

// --json: all firmware text goes to stderr, and stdout holds only the one document
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_puts_the_text_on_stderr_and_one_document_on_stdout() {
    let hub = polling_hub(&["semihosting-console"]).await;
    let url = url_of(&hub);
    let id = attached(&url, true).await;

    let output = bounded(&url, &["--json", "semihosting", "--session", &id]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let found = document(&output);
    assert_eq!(found["ok"], true, "{found}");
    let result = &found["result"];
    assert_eq!(result["session_id"], id.as_str(), "{found}");
    assert_eq!(result["exit"]["success"], true, "{found}");
    assert_eq!(result["lost"], 0, "{found}");
    assert_eq!(result["unsupported"], CONSOLE_UNSUPPORTED, "{found}");
    assert_eq!(
        result["bytes"],
        json!({"stdout": CONSOLE_STDOUT.len(), "stderr": CONSOLE_STDERR.len()}),
        "{found}"
    );
    // The cursor after the last text shown
    assert!(result["next"].is_u64(), "{found}");
    let err = stderr(&output);
    assert_eq!(count_lines(&err, CONSOLE_STDERR.trim_end()), 1, "{err}");
    for line in CONSOLE_STDOUT.lines() {
        assert!(err.contains(line), "{line:?} not on stderr: {err}");
    }
    hub.shutdown().await;
}

// The default prints the text kept before the command started
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_from_before_the_command_prints_by_default() {
    let hub = polling_hub(&["semihosting-console"]).await;
    let url = url_of(&hub);
    let id = attached(&url, true).await;
    // Run to the exit first: all of the text is then from before the next command
    let first = bounded(&url, &["semihosting", "--session", &id]).await;
    assert_eq!(code(&first), Some(0), "{first:?}");

    let kept = bounded(&url, &["semihosting", "--session", &id]).await;
    assert_eq!(code(&kept), Some(0), "{kept:?}");
    assert_eq!(stdout(&kept), CONSOLE_STDOUT, "{kept:?}");
    let err = stderr(&kept);
    assert_eq!(count_lines(&err, CONSOLE_STDERR.trim_end()), 1, "{err}");
    hub.shutdown().await;
}

// Two runs in one session with no race: `next` from the first run's document, reset-halt and
// run, then --from NEXT shows the second run's text in full and ends on its exit only
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn from_the_first_runs_next_shows_the_second_run_in_full_and_its_exit_only() {
    let hub = polling_hub(&["semihosting-console"]).await;
    let url = url_of(&hub);
    let id = attached(&url, true).await;
    let first = bounded(&url, &["--json", "semihosting", "--session", &id]).await;
    assert_eq!(code(&first), Some(0), "{first:?}");
    let next = document(&first)["result"]["next"]
        .as_u64()
        .unwrap_or_else(|| panic!("no next: {first:?}"))
        .to_string();

    let halted = opi_at(&url, &["debug", "reset-halt", "--session", &id]).await;
    assert_eq!(code(&halted), Some(0), "{halted:?}");
    let ran = opi_at(&url, &["debug", "run", "--session", &id]).await;
    assert_eq!(code(&ran), Some(0), "{ran:?}");
    // The scripted program writes the same text each run and ends its second run with an error
    let second = bounded(&url, &["semihosting", "--session", &id, "--from", &next]).await;
    assert_eq!(
        code(&second),
        Some(FIRMWARE_FAILED),
        "ended on the old exit: {second:?}"
    );
    assert_eq!(stdout(&second), CONSOLE_STDOUT, "{second:?}");
    let err = stderr(&second);
    assert_eq!(count_lines(&err, CONSOLE_STDERR.trim_end()), 1, "{err}");
    assert_eq!(count_lines(&err, EXIT_SUCCESS), 0, "{err}");

    // From oldest after the exit: both runs' text (stdout, stderr, stdout, stderr), all of it
    let both = bounded(&url, &["semihosting", "--session", &id]).await;
    assert_eq!(code(&both), Some(FIRMWARE_FAILED), "{both:?}");
    assert_eq!(stdout(&both), CONSOLE_STDOUT.repeat(2), "{both:?}");
    let err = stderr(&both);
    assert_eq!(count_lines(&err, CONSOLE_STDERR.trim_end()), 2, "{err}");
    hub.shutdown().await;
}

// The read starts from oldest unless --from says otherwise; every read sends an idle time
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_read_asks_from_oldest_by_default() {
    for (words, from) in [
        (&[][..], json!("oldest")),
        (&["--from", "latest"][..], json!("latest")),
        (&["--from", "7"][..], json!(7)),
    ] {
        let (url, seen) = recording_hub(
            true,
            vec![(
                "semihosting.read",
                read_answer("", "stdout", 7, 0, Some(success())),
            )],
        )
        .await;
        let mut run = vec!["semihosting", "--session", STUB_SESSION];
        run.extend_from_slice(words);
        let output = bounded(&url, &run).await;
        assert_eq!(code(&output), Some(0), "{words:?}: {output:?}");
        let reads = params_of(&seen, "semihosting.read");
        assert_eq!(reads[0]["from"], from, "{words:?}: {reads:?}");
        assert_eq!(reads[0]["session_id"], STUB_SESSION, "{reads:?}");
        assert_eq!(reads[0]["idle_ms"], READ_IDLE_MS, "{reads:?}");
    }
}

// An error exit gives exit 12 and the line with each member the hub sent
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_exit_ends_with_12_and_names_reason_and_status() {
    let exit = json!({"success": false, "reason": ADP_STOPPED_APPLICATION_EXIT, "exit_status": 3});
    let answers = || {
        vec![
            read_answer("boom\n", "stdout", 5, 0, None),
            read_answer("", "stdout", 5, 0, Some(exit.clone())),
        ]
    };
    let url = stub(answers()).await;
    let output = stub_run(&url, false).await;
    assert_eq!(code(&output), Some(FIRMWARE_FAILED), "{output:?}");
    assert_eq!(stdout(&output), "boom\n", "{output:?}");
    let err = stderr(&output);
    assert_eq!(
        count_lines(&err, "firmware exited: error, reason 0x20026, status 3"),
        1,
        "{err}"
    );

    // A stub hands out each answer once: the --json run gets its own
    let url = stub(answers()).await;
    let output = stub_run(&url, true).await;
    assert_eq!(code(&output), Some(FIRMWARE_FAILED), "{output:?}");
    let found = document(&output);
    assert_eq!(found["ok"], false, "{found}");
    assert_eq!(found["error"]["name"], "firmware_failed", "{found}");
    let data = &found["error"]["data"];
    // The hub's exit object unchanged
    assert_eq!(data["exit"], exit, "{found}");
    assert_eq!(data["session_id"], STUB_SESSION, "{found}");
    assert_eq!(data["bytes"], json!({"stdout": 5, "stderr": 0}), "{found}");
    assert_eq!(data["next"], 5, "{found}");
    pin("semihosting-error-exit", found);
}

// A subcode comes without an exit status; each member the hub left out has no label
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_exit_with_a_subcode_prints_no_status_label() {
    let exit = json!({"success": false, "reason": ADP_STOPPED_RUN_TIME_ERROR_UNKNOWN,
        "subcode": 7});
    let url = stub(vec![read_answer("", "stdout", 0, 0, Some(exit))]).await;

    let output = stub_run(&url, false).await;
    assert_eq!(code(&output), Some(FIRMWARE_FAILED), "{output:?}");
    let err = stderr(&output);
    // After an error exit opi-cli's error line is last; the exit line is the one before it
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(
        lines[lines.len().saturating_sub(2)..],
        [
            "firmware exited: error, reason 0x20023, subcode 7",
            "opi: error: the firmware reported a failure through semihosting SYS_EXIT",
        ],
        "{err}"
    );
    assert!(!err.contains("status"), "{err}");
}

// Bytes the ring lost give one note
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bytes_the_ring_lost_give_one_note() {
    let url = stub(vec![
        read_answer("tail\n", "stdout", 10, 5, None),
        read_answer("", "stdout", 10, 0, Some(success())),
    ])
    .await;

    let output = stub_run(&url, false).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "tail\n", "{output:?}");
    let err = stderr(&output);
    assert_eq!(
        err.lines()
            .filter(|line| line.contains("5 bytes lost"))
            .count(),
        1,
        "{err}"
    );
}

/// Every read after the first: from the last reply's next, at once, with no idle
fn assert_read_at_once(seen: &Requests, nexts: &[u64]) {
    let reads = params_of(seen, "semihosting.read");
    assert!(reads.len() > nexts.len(), "{reads:?}");
    for (read, next) in reads[1..].iter().zip(nexts) {
        assert_eq!(read["from"], *next, "{reads:?}");
    }
    for read in &reads[1..] {
        assert_eq!(read["wait_ms"], 0, "{reads:?}");
        assert!(read.get("idle_ms").is_none(), "{reads:?}");
    }
}

// Firmware that wrote stdout, stderr, stdout and exited before the command started: the exit is
// on every reply, and one read never spans two streams. All of the text shows, in order, then
// the run ends with the exit
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_of_three_runs_with_the_exit_on_every_reply_all_shows_in_order() {
    let answers = || {
        vec![
            ("semihosting.read", exited("one\n", "stdout", 4, "epoch")),
            ("semihosting.read", exited("two\n", "stderr", 8, "epoch")),
            (
                "semihosting.read",
                exited("three\n", "stdout", 14, "timeout"),
            ),
            ("semihosting.read", exited("", "stdout", 14, "timeout")),
        ]
    };
    let (url, seen) = recording_hub(true, answers()).await;
    let output = stub_run(&url, false).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "one\nthree\n", "{output:?}");
    let err = stderr(&output);
    assert!(line_at(&err, "two") < line_at(&err, EXIT_SUCCESS), "{err}");
    assert_read_at_once(&seen, &[4, 8, 14]);

    // --json puts all of the text on stderr, so the order across streams shows there
    let (url, _seen) = recording_hub(true, answers()).await;
    let output = stub_run(&url, true).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let err = stderr(&output);
    let at = |line| line_at(&err, line);
    assert!(at("one") < at("two"), "{err}");
    assert!(at("two") < at("three"), "{err}");
    assert!(at("three") < at(EXIT_SUCCESS), "{err}");
    let found = document(&output);
    assert_eq!(found["result"]["next"], 14, "{found}");
    assert_eq!(
        found["result"]["bytes"],
        json!({"stdout": 10, "stderr": 4}),
        "{found}"
    );
}

// A backlog longer than one read, with the exit on every reply: all of it shows
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backlog_longer_than_one_read_with_the_exit_all_shows() {
    let (url, seen) = recording_hub(
        true,
        vec![
            ("semihosting.read", exited("aaa\n", "stdout", 4, "bytes")),
            ("semihosting.read", exited("bbb\n", "stdout", 8, "bytes")),
            ("semihosting.read", exited("ccc\n", "stdout", 12, "timeout")),
            ("semihosting.read", exited("", "stdout", 12, "timeout")),
        ],
    )
    .await;
    let output = stub_run(&url, false).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "aaa\nbbb\nccc\n", "{output:?}");
    assert_eq!(count_lines(&stderr(&output), EXIT_SUCCESS), 1, "{output:?}");
    assert_read_at_once(&seen, &[4, 8, 12]);
}

// Text that never stops after the exit (a new run could keep it coming): the run still ends,
// with the exit and a note
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_that_never_stops_after_the_exit_still_ends_with_the_exit() {
    // The last answer stays, so every read has text
    let url = stub(vec![exited(TICK, "stdout", TICK_NEXT, "bytes")]).await;
    let output = stub_run(&url, false).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let err = stderr(&output);
    assert_eq!(count_lines(&err, EXIT_SUCCESS), 1, "{err}");
    // The reads after the exit stop at their cap with one note naming where to read on
    let note = format!("text may be left after the exit; read on with --from {TICK_NEXT}");
    assert_eq!(err.matches(note.as_str()).count(), 1, "{err}");
}

// A reply after the exit with no exit is a new run's: its text is not shown, and the run ends
// with the first exit
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_of_a_new_run_after_the_exit_is_not_shown() {
    let url = stub(vec![
        exited("one\n", "stdout", 4, "epoch"),
        read_answer("new run\n", "stdout", 12, 0, None),
    ])
    .await;
    let output = stub_run(&url, false).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "one\n", "{output:?}");
    assert_eq!(count_lines(&stderr(&output), EXIT_SUCCESS), 1, "{output:?}");
}

// A reader that leaves while the text after the exit still shows: the exit is kept, not 9
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_leaving_after_the_exit_keeps_the_exit() {
    let flood = "x".repeat(FLOOD_BYTES - 1) + "\n";
    // The last answer stays, so text with the exit keeps coming
    let url = stub(vec![exited(&flood, "stdout", FLOOD_BYTES as u64, "bytes")]).await;
    let (mut child, _data) = spawned(&url, &["semihosting", "--session", STUB_SESSION]);
    let mut out = child.stdout.take().unwrap();
    let mut first = [0; 64];
    tokio::task::block_in_place(|| out.read_exact(&mut first)).unwrap();
    // Reader leaves as head -c does
    drop(out);
    let exit = ended_within(&mut child, RUN_BOUND, "opi semihosting").await;
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(exit, Some(0), "{err}");
    assert_eq!(
        count_lines(&err, "semihosting ended: stdout_closed"),
        0,
        "{err}"
    );
    assert!(!err.contains("panicked"), "{err}");
}

// A reader that leaves while the reply that brings the exit waits for room on a full stdout:
// the exit is kept, not 9. A text past the pipe holds the writer, the queue then fills, and
// the show of the exit reply after them waits until the reader leaves
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_leaving_while_the_exit_reply_waits_on_a_full_stdout_keeps_the_exit() {
    use common::FILL_WAIT;
    use common::hub::requested_within;
    use common::stall::PIPE_BYTES;
    use opi_cli::out::QUEUE_BATCHES;

    let big = "x".repeat(PIPE_BYTES + 32_768);
    let mut next = big.len() as u64;
    let mut answers = vec![(
        "semihosting.read",
        read_answer(&big, "stdout", next, 0, None),
    )];
    for _ in 0..QUEUE_BATCHES {
        next += TICK.len() as u64;
        answers.push((
            "semihosting.read",
            read_answer(TICK, "stdout", next, 0, None),
        ));
    }
    next += TICK.len() as u64;
    answers.push(("semihosting.read", exited(TICK, "stdout", next, "timeout")));
    let reads = answers.len();
    let (url, seen) = recording_hub(true, answers).await;
    let (mut child, _data) = spawned(&url, &["semihosting", "--session", STUB_SESSION]);
    // Stdout is not read, so the exit reply comes while every earlier one is still held
    requested_within(&seen, "semihosting.read", reads, RUN_BOUND).await;
    tokio::time::sleep(FILL_WAIT).await;
    // Reader leaves without reading
    drop(child.stdout.take());
    let exit = ended_within(&mut child, RUN_BOUND, "opi semihosting").await;
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(exit, Some(0), "{err}");
    assert_eq!(count_lines(&err, EXIT_SUCCESS), 1, "{err}");
    assert_eq!(
        count_lines(&err, "semihosting ended: stdout_closed"),
        0,
        "{err}"
    );
    // The exit reply was the last read: the run waited on stdout, not on the hub
    let seen_reads = methods(&seen)
        .iter()
        .filter(|method| *method == "semihosting.read")
        .count();
    assert_eq!(seen_reads, reads, "{:?}", methods(&seen));
}

// A failed read after an exit with text is let go: the run still ends with that exit
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_read_after_an_exit_with_text_still_ends_with_the_exit() {
    let exit = json!({"success": false, "reason": ADP_STOPPED_APPLICATION_EXIT, "exit_status": 1});
    let url = stub(vec![
        read_answer("last\n", "stdout", 5, 0, Some(exit)),
        session_detached(),
    ])
    .await;

    let output = stub_run(&url, false).await;
    assert_eq!(code(&output), Some(FIRMWARE_FAILED), "{output:?}");
    assert_eq!(stdout(&output), "last\n", "{output:?}");
    let err = stderr(&output);
    assert_eq!(
        count_lines(&err, "firmware exited: error, reason 0x20026, status 1"),
        1,
        "{err}"
    );
    assert!(!err.contains("semihosting ended"), "{err}");
}

// Text of a stream this build does not know is shown, with one note that says where
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_of_an_unknown_stream_is_shown_with_a_note_naming_where() {
    for (json, to) in [(false, "stdout"), (true, "stderr")] {
        let url = stub(vec![
            read_answer("odd\n", "synthetic", 4, 0, None),
            read_answer("", "stdout", 4, 0, Some(success())),
        ])
        .await;
        let output = stub_run(&url, json).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let note =
            format!("opi: note: text of a stream this opi-cli does not know follows on {to}");
        let err = stderr(&output);
        assert_eq!(count_lines(&err, &note), 1, "{err}");
        if json {
            assert_eq!(
                document(&output)["result"]["bytes"]["stdout"],
                4,
                "{output:?}"
            );
            assert_eq!(count_lines(&err, "odd"), 1, "{err}");
        } else {
            assert_eq!(stdout(&output), "odd\n", "{output:?}");
        }
    }
}

// A session closed before the firmware exits (detached, or unknown to the hub): exit 9, the run
// document as error data
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_closed_before_the_exit_ends_9_session_closed() {
    for refusal in [session_detached(), unknown_session()] {
        let url = tick_then(refusal.clone()).await;
        let output = stub_run(&url, true).await;
        assert_eq!(code(&output), Some(UNCERTAIN), "{output:?}");
        let data = ended_data(&json!(STUB_SESSION), 7, &json!(TICK_NEXT), "session_closed");
        assert_ended(&output, "session_closed", &data);

        let url = tick_then(refusal).await;
        let output = stub_run(&url, false).await;
        assert_eq!(code(&output), Some(UNCERTAIN), "{output:?}");
        assert_eq!(stdout(&output), TICK, "{output:?}");
        let err = stderr(&output);
        assert!(
            line_at(&err, "semihosting ended: session_closed") < line_at(&err, "opi: error:"),
            "{err}"
        );
    }
}

// A connection lost with no session end: exit 3, as for every other command
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_connection_ends_3_connection_closed() {
    let url = tick_then(Value::Null).await;
    let output = stub_run(&url, true).await;
    assert_eq!(code(&output), Some(HUB), "{output:?}");
    let found = last_document(&output);
    assert_eq!(found["ok"], false, "{found}");
    assert_eq!(found["error"]["name"], "connection_closed", "{found}");
    let message = found["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("semihosting reading stopped: the connection to opi-hub was lost"),
        "{found}"
    );
}

/// Stub hub whose first semihosting read gives a line and whose second is cut by a stop
async fn stopping_hub() -> (String, Requests) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (listener, url) = tls_listener().await;
    let requests = Requests::default();
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        let stream = next_tls(&listener).await;
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut reads = 0;
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            seen.lock().unwrap().push(request.clone());
            let mut reply = match request["method"].as_str().unwrap_or_default() {
                "hub.negotiate" => json!({"result": accepted()}),
                "semihosting.read" if reads == 0 => {
                    reads += 1;
                    read_answer(TICK, "stdout", TICK_NEXT, 0, None)
                }
                "semihosting.read" => {
                    let notice = hub_stopping();
                    socket.send(Message::text(notice.to_string())).await.ok();
                    close_stopping(socket).await;
                    return;
                }
                _ => json!({"error": {"code": -32601, "message": "method not found"}}),
            };
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = request["id"].clone();
            if socket.send(Message::text(reply.to_string())).await.is_err() {
                return;
            }
        }
    });
    (url, requests)
}

// A hub stop during a read: the stop note, exit 3 hub_stopped, the cause in the document
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stop_during_a_read_ends_3_hub_stopped_with_the_cause() {
    let (url, requests) = stopping_hub().await;
    let output = stub_run(&url, true).await;
    assert_eq!(code(&output), Some(HUB), "{output:?}");
    let mut data = ended_data(&json!(STUB_SESSION), 7, &json!(TICK_NEXT), "hub_stopped");
    data["cause"] = json!(RTT_STOP_CAUSE);
    assert_ended(&output, "hub_stopped", &data);
    let message = document(&output)["error"]["message"].clone();
    assert!(
        message
            .as_str()
            .unwrap()
            .ends_with(&format!(" (opi-hub stopped: {RTT_STOP_CAUSE})")),
        "{message}"
    );
    let err = stderr(&output);
    assert_eq!(
        count_lines(
            &err,
            &format!("opi: note: opi-hub stopped: {RTT_STOP_CAUSE}")
        ),
        1,
        "{err}"
    );
    assert_eq!(count_lines(&err, TICK.trim_end()), 1, "{err}");
    assert_eq!(
        methods(&requests)
            .iter()
            .filter(|method| *method == "semihosting.read")
            .count(),
        2
    );
}

// Ctrl-C while a read waits: exit 10 interrupted, the run document as error data
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_during_a_read_ends_10_interrupted() {
    let answers = vec![("semihosting.read", unanswered())];
    let words = ["--session", STUB_SESSION];
    let ended = signalled_at(answers, &words, "semihosting.read", interrupt).await;
    assert_interrupted(&ended, &json!(STUB_SESSION));
}

// SIGTERM, as a supervisor stops it, ends the same way
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_during_a_read_ends_10_interrupted() {
    let answers = vec![("semihosting.read", unanswered())];
    let words = ["--session", STUB_SESSION];
    let ended = signalled_at(answers, &words, "semihosting.read", common::terminate).await;
    assert_interrupted(&ended, &json!(STUB_SESSION));
}

// Two signals close together while a read waits: exit 10, never 0
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_signals_close_together_during_a_read_end_10() {
    let twice: [fn(&Child); 2] = [
        |child| {
            interrupt(child);
            interrupt(child);
        },
        |child| {
            common::terminate(child);
            common::terminate(child);
        },
    ];
    for signal in twice {
        let answers = vec![("semihosting.read", unanswered())];
        let words = ["--session", STUB_SESSION];
        let (exit, _, err) = signalled_at(answers, &words, "semihosting.read", signal).await;
        assert_eq!(exit, Some(CANCELLED), "{err}");
    }
}

// A second Ctrl-C or SIGTERM while the end waits on a stdout nobody reads: exit 10, never 0
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_signal_while_stdout_is_full_ends_10() {
    use common::{SECOND_SIGNAL_GAP, filled};

    let signals: [fn(&Child); 2] = [interrupt, common::terminate];
    for signal in signals {
        let flood = "x".repeat(FLOOD_BYTES - 1) + "\n";
        // The last answer stays, so the text never ends
        let url = stub(vec![read_answer(
            &flood,
            "stdout",
            FLOOD_BYTES as u64,
            0,
            None,
        )])
        .await;
        // Stdout is never read, so the pipe fills and holds the writer
        let args = ["--hub", &url, "semihosting", "--session", STUB_SESSION];
        let (_unread, writer) = std::io::pipe().unwrap();
        let (mut command, _data) = opi_command(&args);
        own_process_group(&mut command);
        let mut child = command.stdout(writer.try_clone().unwrap()).spawn().unwrap();
        filled(writer).await;
        signal(&child);
        tokio::time::sleep(SECOND_SIGNAL_GAP).await;
        // Stall proven: the first signal alone did not end it
        assert!(
            child.try_wait().unwrap().is_none(),
            "ended at the first signal"
        );
        signal(&child);
        let exit = ended_within(&mut child, SIGNAL_MARGIN, "opi semihosting").await;
        assert_eq!(exit, Some(CANCELLED));
    }
}

// A read with no answer in time is sent again from the same byte, with one note; the text
// and the exit after it still show
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_with_no_answer_in_time_is_sent_again_from_the_same_byte() {
    let (url, seen) = recording_hub(
        true,
        vec![
            (
                "semihosting.read",
                read_answer(TICK, "stdout", TICK_NEXT, 0, None),
            ),
            ("semihosting.read", unanswered()),
            (
                "semihosting.read",
                exited("tick 1\n", "stdout", 14, "timeout"),
            ),
            ("semihosting.read", exited("", "stdout", 14, "timeout")),
        ],
    )
    .await;
    let output = tokio::time::timeout(
        SLOW_READ_BOUND,
        opi_at(&url, &["semihosting", "--session", STUB_SESSION]),
    )
    .await
    .expect("no end within one slow read");
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "tick 0\ntick 1\n", "{output:?}");
    let err = stderr(&output);
    assert_eq!(err.matches(SLOW_READ).count(), 1, "{err}");
    let reads = params_of(&seen, "semihosting.read");
    assert_eq!(reads[1]["from"], TICK_NEXT, "{reads:?}");
    assert_eq!(reads[2]["from"], TICK_NEXT, "{reads:?}");
}

// Ctrl-C before a session is picked, and during the connect: exit 10, no session in the document
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_before_a_session_is_picked_ends_10_interrupted() {
    let picking = vec![("session.list", unanswered())];
    let ended = signalled_at(picking, &[], "session.list", interrupt).await;
    assert_interrupted(&ended, &Value::Null);

    let connecting = vec![("hub.negotiate", unanswered())];
    let words = ["--session", STUB_SESSION];
    let ended = signalled_at(connecting, &words, "hub.negotiate", interrupt).await;
    assert_interrupted(&ended, &Value::Null);
}

// A reader that leaves (| head): exit 9 stdout_closed
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_closing_stdout_ends_9_stdout_closed() {
    let flood = "x".repeat(FLOOD_BYTES - 1) + "\n";
    // The last answer stays, so the text never ends
    let url = stub(vec![read_answer(
        &flood,
        "stdout",
        FLOOD_BYTES as u64,
        0,
        None,
    )])
    .await;
    let (mut child, _data) = spawned(&url, &["semihosting", "--session", STUB_SESSION]);
    let mut out = child.stdout.take().unwrap();
    let mut first = [0; 64];
    tokio::task::block_in_place(|| out.read_exact(&mut first)).unwrap();
    // Reader leaves as head -c does
    drop(out);
    let exit = ended_within(&mut child, SIGNAL_MARGIN, "opi semihosting").await;
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(exit, Some(UNCERTAIN), "{err}");
    assert_eq!(
        count_lines(&err, "semihosting ended: stdout_closed"),
        1,
        "{err}"
    );
    assert!(!err.contains("panicked"), "{err}");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stdout_that_cannot_be_written_is_no_reader_that_left() {
    // The last answer stays, so the text never ends
    let url = stub(vec![read_answer(TICK, "stdout", TICK_NEXT, 0, None)]).await;
    let words = ["--hub", &url, "semihosting", "--session", STUB_SESSION];
    assert_eq!(common::told_on_a_full_disk(&words).await, Some(USAGE));
    assert_eq!(
        common::exit_with_both_streams_full(&words).await,
        Some(USAGE)
    );
}

/// The end document is the only write; a firmware failure keeps its exit
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_document_that_cannot_be_written_is_told() {
    let failed = json!({"success": false, "exit_status": 3});
    for (firmware, exit) in [(success(), USAGE), (failed, FIRMWARE_FAILED)] {
        let url = stub(vec![read_answer("", "stdout", 0, 0, Some(firmware))]).await;
        let session = ["semihosting", "--session", STUB_SESSION];
        let words = [&["--json", "--hub", &url][..], &session].concat();
        assert_eq!(common::told_on_a_full_disk(&words).await, Some(exit));
    }
}

// A session attached without the flag
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_attached_without_the_flag_gives_the_attach_hint_and_exit_2() {
    let hub = polling_hub(&["semihosting-console"]).await;
    let url = url_of(&hub);
    let id = attached(&url, false).await;

    let output = bounded(&url, &["semihosting", "--session", &id]).await;
    assert_eq!(code(&output), Some(USAGE), "{output:?}");
    assert_eq!(stdout(&output), "", "{output:?}");
    assert!(stderr(&output).contains(OFF_HINT), "{output:?}");
    hub.shutdown().await;
}

// attach --semihosting on a probe that already has a session gets the usual refusal
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_semihosting_attach_on_a_probe_with_a_session_gets_the_usual_probe_in_session_refusal() {
    let hub = polling_hub(&["semihosting-console"]).await;
    let url = url_of(&hub);
    attached(&url, false).await;

    let plain = bounded(&url, &["session", "attach", "--target", TARGET]).await;
    let flagged = bounded(
        &url,
        &["session", "attach", "--target", TARGET, "--semihosting"],
    )
    .await;
    assert_ne!(code(&plain), Some(0), "{plain:?}");
    assert!(stderr(&plain).contains(IN_SESSION), "{plain:?}");
    assert_eq!(code(&flagged), code(&plain), "{flagged:?}");
    let err = stderr(&flagged);
    assert!(err.contains(IN_SESSION), "{err}");
    assert!(!err.contains("semihosting"), "{err}");
    hub.shutdown().await;
}

// A run after the exit clears it, so the next command ends on the new run's exit, not the old one
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_after_the_exit_clears_it_for_the_next_command() {
    let hub = polling_hub(&["semihosting-console"]).await;
    let url = url_of(&hub);
    let id = attached(&url, true).await;
    let first = bounded(&url, &["semihosting", "--session", &id]).await;
    assert_eq!(code(&first), Some(0), "{first:?}");

    // The scripted program starts again on the run and ends with an error exit this time
    opi_at(&url, &["debug", "run", "--session", &id]).await;
    let again = bounded(&url, &["semihosting", "--session", &id, "--from", "latest"]).await;
    assert_eq!(
        code(&again),
        Some(FIRMWARE_FAILED),
        "ended on the old exit after a run: {again:?}"
    );
    let err = stderr(&again);
    assert_eq!(count_lines(&err, EXIT_SUCCESS), 0, "{err}");
    hub.shutdown().await;
}
