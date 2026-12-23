//! opi rtt against in-process opi-hub with the scripted RTT target

mod common;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Output};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::hub::{
    RTT_STOP_CAUSE, Requests, STUB_SESSION, TARGET, accepted, client, code, control_answers,
    controller, log_lines, methods, opi_at, owned, params_of, pinging_hub, polling_hub,
    polling_hub_with, recording_hub, requested, requested_within, rtt_hub, rtt_subscribed,
    rtt_text, rtt_text_stopped, scripted_hub, scripted_worker, session_detached, state_refusal,
    stderr, stdout, stopping_rtt_hub, unanswered, unknown_session, unowned_session, url_of,
    warnings, worker_config,
};
use common::stall::{BOUND, PIPE_BYTES, STALL, Stalled, stall_hub};
use common::{
    CLOSED, CONTROL_BLOCK, CONTROL_BLOCK_ADDRESS, LINE_BOUND, SIGNAL_MARGIN, TEXT_SECTION, TICKS,
    command, command_with_stdin, document, elf_with, elf_with_symbols, example, interrupt, opi,
    own_process_group, temp_dir,
};
use object::elf::{SHN_ABS, SHN_UNDEF};
use opi_cli::out::QUEUE_BATCHES;
use opi_client::{Client, ClientError};
use opi_hub::HubServerTask;
use opi_protocol::{
    RttFrom, RttFromWord, RttRead, RttReadLimit, RttReadParams, RttSubscribe, RttSubscribeParams,
    RttWaitMs, SessionId,
};
use opi_symbols::test_elf::TestElf;
use serde_json::{Value, json};

/// Ctrl-C to exit with stdin held open
const HELD_STDIN_END: Duration = Duration::from_secs(2);
/// Session close to exit
const CLOSE_END: Duration = Duration::from_millis(500);
/// First stdin byte to whole echo printed
const ECHO_BOUND: Duration = Duration::from_millis(2500);
/// Echo in the ring until the run reads it, one read wait plus margin
const ECHO_GRACE: Duration = Duration::from_secs(2);
/// Line written to the target until printed: well inside the 1000 ms read wait, with
/// margin over the scripted hub's 100 ms status poll that drains the echo
const PROMPT_BOUND: Duration = Duration::from_millis(700);
/// Wait of every read after the first, in ms
const READ_WAIT_MS: u64 = 1000;
/// Idle of every read after the first, in ms
const READ_IDLE_MS: u64 = 1;
/// 40 bytes, so three writes of at most 16 bytes
const LONG_LINE: &str = "0123456789abcdefghijklmnopqrstuvwxyzABC\n";

async fn logging_hub(scenario: &str, log: &Path) -> HubServerTask {
    polling_hub(&[scenario, "--command-log", log.to_str().unwrap()]).await
}

async fn subscribe(client: &Client, id: SessionId) -> Result<u64, ClientError> {
    let params = RttSubscribeParams {
        session_id: id,
        channel: 0,
        control_block: None,
    };
    Ok(client.call::<RttSubscribe>(params).await?.epoch)
}

/// Read up channel 0 until the ring holds `next` bytes
async fn filled(client: &Client, id: SessionId, next: u64) {
    let started = Instant::now();
    loop {
        let params = RttReadParams {
            session_id: id,
            channel: 0,
            from: RttFrom::Word(RttFromWord::Oldest),
            max_bytes: RttReadLimit::new(1024).unwrap(),
            wait_ms: RttWaitMs::new(200).unwrap(),
            idle_ms: None,
        };
        if client.call::<RttRead>(params).await.unwrap().next >= next {
            return;
        }
        assert!(
            started.elapsed() < LINE_BOUND,
            "ring never held {next} bytes"
        );
    }
}

/// opi rtt child, stdout bytes as they arrive
struct Run {
    child: Child,
    chunks: mpsc::Receiver<Vec<u8>>,
    out: Vec<u8>,
    stdin: Option<ChildStdin>,
    _data: tempfile::TempDir,
}

/// How a run ended
struct Ended {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    fn start(url: &str, words: &[&str]) -> Self {
        Self::spawn(url, words, false)
    }

    /// Run with stdin piped and held open by the test
    fn with_stdin(url: &str, words: &[&str]) -> Self {
        Self::spawn(url, words, true)
    }

    /// Run with --input and stdin held open, or without both
    fn input(url: &str, mut words: Vec<&str>, input: bool) -> Self {
        if input {
            words.push("--input");
        }
        Self::spawn(url, &words, input)
    }

    fn spawn(url: &str, words: &[&str], piped: bool) -> Self {
        let data = temp_dir();
        let mut args = vec!["--hub", url, "rtt"];
        args.extend(words);
        let vars = [("OPI_HUB_DATA_DIR".to_owned(), OsString::from(data.path()))];
        let program = Path::new(env!("CARGO_BIN_EXE_opi"));
        let mut command = if piped {
            command_with_stdin(program, &args, &vars)
        } else {
            command(program, &args, &vars)
        };
        own_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let (sender, chunks) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(read) = stdout.read(&mut buffer) {
                if read == 0 || sender.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            chunks,
            out: Vec::new(),
            stdin,
            _data: data,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }

    /// Stdout so far once it holds wanted, bounded
    fn until(&mut self, wanted: &str) -> String {
        self.until_within(wanted, LINE_BOUND)
    }

    /// Stdout so far once it holds wanted, within bound
    fn until_within(&mut self, wanted: &str, bound: Duration) -> String {
        let started = Instant::now();
        while !self.text().contains(wanted) {
            let left = bound.saturating_sub(started.elapsed());
            match self.chunks.recv_timeout(left) {
                Ok(chunk) => self.out.extend(chunk),
                Err(error) => panic!(
                    "opi rtt never printed {wanted:?} ({error}): {:?}",
                    self.text()
                ),
            }
        }
        self.text()
    }

    /// Stdout printed by the end of window
    fn within(&mut self, window: Duration) -> String {
        let deadline = Instant::now() + window;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.chunks.recv_timeout(left) {
                Ok(chunk) => self.out.extend(chunk),
                Err(_) => break,
            }
        }
        self.text()
    }

    fn write(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    /// End of input, stdin closed
    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Exit within bound, else kill and fail, then all output
    async fn ended_within(&mut self, bound: Duration) -> Ended {
        let started = Instant::now();
        let code = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status.code();
            }
            assert!(
                started.elapsed() < bound,
                "opi rtt still ran {bound:?} later: {:?}",
                self.text()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        while let Ok(chunk) = self.chunks.recv_timeout(LINE_BOUND) {
            self.out.extend(chunk);
        }
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            pipe.read_to_string(&mut stderr).unwrap();
        }
        Ended {
            code,
            stdout: self.text(),
            stderr,
        }
    }

    /// Ctrl-C, then how the run ended
    async fn interrupt(&mut self, bound: Duration) -> Ended {
        self.signalled(interrupt, bound).await
    }

    /// Signal sent, then how the run ended
    async fn signalled(&mut self, signal: fn(&Child), bound: Duration) -> Ended {
        signal(&self.child);
        self.ended_within(bound).await
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        // Kill only own child
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn json_lines(text: &str) -> Vec<Value> {
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("not JSON: {line}")))
        .collect()
}

fn text_line(offset: u64, text: &str) -> Value {
    json!({"channel": 0, "offset": offset, "text": text})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn from_oldest_prints_the_kept_text_exactly_and_ctrl_c_ends_on_stderr() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let mut run = Run::start(&url, &["--session", &id.to_string(), "--from", "oldest"]);
    assert_eq!(run.until("tick 2\n"), TICKS);
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(ended.stdout, TICKS, "stdout carries target bytes only");
    assert!(
        ended.stderr.contains("rtt ended: interrupted (next 21)"),
        "{}",
        ended.stderr
    );
    owner.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_start_skips_kept_text_and_prints_what_a_new_epoch_brings() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    // Another subscriber holds the ring filled
    subscribe(&owner, id).await.unwrap();
    filled(&owner, id, 21).await;
    let mut run = Run::start(&url, &["--session", &id.to_string()]);
    assert_eq!(run.within(Duration::from_secs(1)), "", "kept text printed");
    owner.session(id).reset().await.unwrap();
    assert_eq!(run.until("tick 2\n"), TICKS);
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(ended.stdout, TICKS);
    assert!(ended.stderr.contains("epoch 2"), "{}", ended.stderr);
    owner.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn from_an_offset_prints_from_that_byte() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    subscribe(&owner, id).await.unwrap();
    filled(&owner, id, 21).await;
    let mut run = Run::start(&url, &["--session", &id.to_string(), "--from", "7"]);
    assert_eq!(run.until("tick 2\n"), "tick 1\ntick 2\n");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert!(ended.stderr.contains("(next 21)"), "{}", ended.stderr);
    owner.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_prints_one_line_per_text_line_then_the_final_document() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let id = id.to_string();
    let mut run = Run::start(&url, &["--json", "--session", &id, "--from", "oldest"]);
    run.until("\"tick 2\"");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let lines = json_lines(&ended.stdout);
    assert_eq!(
        lines[..3],
        [
            text_line(0, "tick 0"),
            text_line(7, "tick 1"),
            text_line(14, "tick 2")
        ]
    );
    assert_eq!(lines.len(), 4, "{}", ended.stdout);
    assert_eq!(lines[3]["schema"], "opi-cli/1", "{}", lines[3]);
    assert_eq!(lines[3]["ok"], true, "{}", lines[3]);
    assert_eq!(
        lines[3]["result"],
        json!({"ended": "interrupted", "next": 21, "lost": 0})
    );
    owner.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_mid_run_gives_an_epoch_line_then_the_text_again() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let mut run = Run::start(
        &url,
        &["--json", "--session", &id.to_string(), "--from", "oldest"],
    );
    run.until("\"tick 2\"");
    owner.session(id).reset().await.unwrap();
    run.until("\"offset\":35");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let lines = json_lines(&ended.stdout);
    assert_eq!(
        lines[3..7],
        [
            json!({"channel": 0, "epoch": 2}),
            text_line(21, "tick 0"),
            text_line(28, "tick 1"),
            text_line(35, "tick 2"),
        ],
        "{}",
        ended.stdout
    );
    owner.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_is_echoed_and_a_long_line_goes_in_three_writes_within_the_bound() {
    let log_dir = temp_dir();
    let log = log_dir.path().join("commands.log");
    let hub = logging_hub("rtt", &log).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, false).await;
    let args = [
        "--session",
        &id.to_string(),
        "--channel",
        "1",
        "--input",
        "--down-channel",
        "0",
    ];
    let mut run = Run::with_stdin(&url, &args);
    // Written before the run is ready, piped input waits for it
    run.write(b"hello\n");
    assert_eq!(run.until("hello\n"), "hello\n");
    let writes = |log: &Path| {
        log_lines(log)
            .iter()
            .filter(|line| *line == "rtt_write")
            .count()
    };
    let before = writes(&log);
    let started = Instant::now();
    run.write(LONG_LINE.as_bytes());
    run.until(LONG_LINE);
    let elapsed = started.elapsed();
    eprintln!("40-byte echo printed {elapsed:?} after the first byte written");
    assert!(elapsed < ECHO_BOUND, "echo took {elapsed:?}");
    assert_eq!(run.text(), format!("hello\n{LONG_LINE}"));
    assert_eq!(writes(&log) - before, 3);
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    hub.shutdown().await;
}

/// The `rtt.read` params of an `opi rtt` run on a scripted hub: a read with no text,
/// one with a line, then a refusal that ends the run
async fn read_params(words: &[&str]) -> Vec<Value> {
    let (url, requests) = recording_hub(
        true,
        vec![
            ("rtt.subscribe", rtt_subscribed()),
            ("rtt.read", rtt_text("", 0)),
            ("rtt.read", rtt_text("one\n", 4)),
            ("rtt.read", unknown_session()),
        ],
    )
    .await;
    let mut args = vec!["--json", "rtt", "--session", STUB_SESSION];
    args.extend_from_slice(words);
    let output = opi_at(&url, &args).await;
    let reads = params_of(&requests, "rtt.read");
    assert_eq!(reads.len(), 3, "{words:?}: {output:?}");
    reads
}

/// A read that waits 1000 ms and answers 1 ms after the last new text
fn assert_follow_on(read: &Value) {
    assert_eq!(read["wait_ms"], READ_WAIT_MS, "{read}");
    assert_eq!(read["idle_ms"], READ_IDLE_MS, "{read}");
}

// the first read of the default start fixes latest with wait 0 and no idle;
// every read after it waits 1000 ms with idle 1
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_start_reads_once_without_idle_then_every_read_sends_idle_1() {
    let reads = read_params(&[]).await;
    assert_eq!(reads[0]["from"], "latest", "{reads:?}");
    assert_eq!(reads[0]["wait_ms"], 0, "{reads:?}");
    assert!(reads[0].get("idle_ms").is_none(), "{reads:?}");
    for read in &reads[1..] {
        assert_follow_on(read);
    }
}

// with a start the run need not fix, every read sends idle 1
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn from_oldest_every_read_sends_idle_1() {
    let reads = read_params(&["--from", "oldest"]).await;
    assert_eq!(reads[0]["from"], "oldest", "{reads:?}");
    for read in &reads {
        assert_follow_on(read);
    }
}

// a line the target writes once, then nothing, prints well inside the read
// wait. Each line is written just after the previous one printed, so a new read has just
// started and a read held to its wait would print it about 1000 ms later
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_written_once_prints_well_inside_the_read_wait() {
    let (hub, url) = rtt_hub().await;
    let id = unowned_session(&url, TARGET, None, false).await;
    let args = [
        "--session",
        &id.to_string(),
        "--channel",
        "1",
        "--input",
        "--down-channel",
        "0",
    ];
    let mut run = Run::with_stdin(&url, &args);
    run.write(b"ready\n");
    run.until("ready\n");
    for line in ["first\n", "second\n"] {
        let started = Instant::now();
        run.write(line.as_bytes());
        run.until(line);
        let elapsed = started.elapsed();
        eprintln!("{line:?} printed {elapsed:?} after it was written");
        assert!(elapsed < PROMPT_BOUND, "{line:?} took {elapsed:?}");
    }
    assert_eq!(run.text(), "ready\nfirst\nsecond\n");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_line_is_printed_as_a_line_before_the_final_document() {
    let (hub, url) = rtt_hub().await;
    let id = unowned_session(&url, TARGET, None, false).await;
    let args = [
        "--json",
        "--session",
        &id.to_string(),
        "--channel",
        "1",
        "--input",
        "--down-channel",
        "0",
    ];
    let mut run = Run::with_stdin(&url, &args);
    run.write(b"abc");
    // Echo is in the ring, so the waiting read of the run gets it
    let observer = client(&url, "observer").await;
    let params = RttSubscribeParams {
        session_id: id,
        channel: 1,
        control_block: None,
    };
    observer.call::<RttSubscribe>(params).await.unwrap();
    let started = Instant::now();
    let next = loop {
        let params = RttReadParams {
            session_id: id,
            channel: 1,
            from: RttFrom::Word(RttFromWord::Oldest),
            max_bytes: RttReadLimit::new(1024).unwrap(),
            wait_ms: RttWaitMs::new(200).unwrap(),
            idle_ms: None,
        };
        let reply = observer.call::<RttRead>(params).await.unwrap();
        if reply.text.ends_with("abc") {
            break reply.next;
        }
        assert!(started.elapsed() < LINE_BOUND, "no echo of abc");
    };
    assert_eq!(
        run.within(ECHO_GRACE),
        "",
        "a partial line waits for its end"
    );
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let lines = json_lines(&ended.stdout);
    assert_eq!(lines.len(), 2, "{}", ended.stdout);
    assert_eq!(
        lines[0],
        json!({"channel": 1, "offset": next - 3, "text": "abc"})
    );
    assert_eq!(
        lines[1]["result"],
        json!({"ended": "interrupted", "next": next, "lost": 0})
    );
    observer.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_with_stdin_held_open_ends_at_once() {
    for written in [false, true] {
        let (hub, url) = rtt_hub().await;
        let id = unowned_session(&url, TARGET, None, false).await;
        let id = id.to_string();
        let mut run = Run::with_stdin(&url, &["--session", &id, "--from", "oldest", "--input"]);
        run.until("tick 2\n");
        if written {
            run.write(b"one line\n");
        }
        let ended = run.interrupt(HELD_STDIN_END).await;
        assert_eq!(ended.code, Some(0), "written {written}: {}", ended.stderr);
        assert!(
            ended.stderr.contains("rtt ended: interrupted"),
            "{}",
            ended.stderr
        );
        hub.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_is_released_when_stdin_ends_and_reading_goes_on() {
    let (hub, url) = rtt_hub().await;
    let id = unowned_session(&url, TARGET, None, false).await;
    let observer = client(&url, "observer").await;
    let mut run = Run::with_stdin(
        &url,
        &["--session", &id.to_string(), "--from", "oldest", "--input"],
    );
    run.until("tick 2\n");
    assert!(
        controller(&observer, id).await.is_some(),
        "--input took control"
    );
    run.close_stdin();
    let started = Instant::now();
    while controller(&observer, id).await.is_some() {
        assert!(
            started.elapsed() < LINE_BOUND,
            "control kept after input ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(run.running(), "the run ended with its input");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    observer.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_while_another_client_holds_control_exits_6_and_prints_nothing() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let id = id.to_string();
    let output = opi_at(&url, &["rtt", "--session", &id, "--input"]).await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    assert_eq!(stdout(&output), "");
    assert!(stderr(&output).contains("gdb-user"), "{}", stderr(&output));
    // Reading needs no control
    let mut run = Run::start(&url, &["--session", &id, "--from", "oldest"]);
    run.until("tick 2\n");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    owner.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_session_or_two_without_a_choice_exit_2_session_needed() {
    let (hub, url) = rtt_hub().await;
    let output = opi_at(&url, &["--json", "rtt"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "session_needed");
    hub.shutdown().await;

    let hub = polling_hub_with(example("two_probe_worker"), &["success"]).await;
    let url = url_of(&hub);
    let owner = client(&url, "gdb-user").await;
    for probe in ["scripted-probe", "scripted-probe-2"] {
        owner
            .attach(probe, Some(TARGET), None, false, None)
            .await
            .unwrap();
    }
    let output = opi_at(&url, &["--json", "rtt"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "session_needed");
    owner.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_without_rtt_exits_5_with_the_hubs_message() {
    let hub = polling_hub(&["success"]).await;
    let url = url_of(&hub);
    let (owner, id) = owned(&url).await;
    let Err(ClientError::Hub { message, .. }) = subscribe(&owner, id).await else {
        panic!("the scenario has no RTT")
    };
    let output = opi_at(&url, &["rtt", "--session", &id.to_string()]).await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    assert_eq!(stdout(&output), "");
    assert!(stderr(&output).contains(&message), "{}", stderr(&output));
    owner.close().await;
    hub.shutdown().await;
}

#[test]
fn bad_flags_are_usage_errors() {
    for (args, named) in [
        (&["rtt", "--down-channel", "0"][..], "--input"),
        (&["rtt", "--from", "newest"], "newest"),
        (&["rtt", "--from", "-1"], "-1"),
    ] {
        let output = opi(args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(stderr(&output).contains(named), "{args:?}: {output:?}");
    }
}

#[test]
fn elf_and_control_block_together_or_a_bad_address_are_usage_errors() {
    let conflict = ["rtt", "--elf", "app.elf", "--control-block", "0x1"];
    let output = opi(&conflict, &[]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    for named in ["--elf", "--control-block"] {
        assert!(stderr(&output).contains(named), "{named}: {output:?}");
    }

    let output = opi(&["rtt", "--control-block", "0xZZ"], &[]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(stderr(&output).contains("0xZZ"), "{output:?}");
}

/// The `rtt.subscribe` params an `opi rtt` run sends a scripted hub
async fn subscribe_params(words: &[&str]) -> Value {
    let (url, requests) = recording_hub(
        true,
        vec![
            ("rtt.subscribe", rtt_subscribed()),
            ("rtt.read", unknown_session()),
        ],
    )
    .await;
    let id = "sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e";
    let mut args = vec!["--json", "rtt", "--session", id];
    args.extend_from_slice(words);
    let output = opi_at(&url, &args).await;
    let subscribe = params_of(&requests, "rtt.subscribe");
    assert_eq!(subscribe.len(), 1, "{words:?}: {output:?}");
    subscribe[0].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elf_sends_the_control_block_address_of_its_segger_rtt_symbol() {
    let dir = temp_dir();
    let elf = elf_with(dir.path(), "app.elf", &[CONTROL_BLOCK]);
    let params = subscribe_params(&["--elf", &elf]).await;
    assert_eq!(
        params["control_block"],
        json!({"address": CONTROL_BLOCK_ADDRESS}),
        "{params}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elf_sends_the_first_control_block_in_a_section_in_symbol_table_order() {
    let dir = temp_dir();
    let symbols = [
        (CONTROL_BLOCK, 0x2000_0000, SHN_UNDEF),
        (CONTROL_BLOCK, 0x2000_0400, SHN_ABS),
        (CONTROL_BLOCK, 0x2400_0400, TEXT_SECTION),
        (CONTROL_BLOCK, 0x2400_0000, TEXT_SECTION),
    ];
    let elf = elf_with_symbols(dir.path(), "several.elf", &symbols);
    let params = subscribe_params(&["--elf", &elf]).await;
    assert_eq!(
        params["control_block"],
        json!({"address": 0x2400_0400}),
        "{params}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_block_sends_the_address_given_in_hex_or_decimal() {
    for address in ["0x24000000", "603979776"] {
        let params = subscribe_params(&["--control-block", address]).await;
        assert_eq!(
            params["control_block"],
            json!({"address": CONTROL_BLOCK_ADDRESS}),
            "{address}: {params}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_either_option_no_control_block_is_sent() {
    let params = subscribe_params(&[]).await;
    assert!(params.get("control_block").is_none(), "{params}");
}

#[test]
fn an_elf_with_no_control_block_symbol_in_a_section_exits_2_before_any_hub_contact() {
    let dir = temp_dir();
    let not_elf = dir.path().join("notes.txt");
    std::fs::write(&not_elf, b"_SEGGER_RTT is not an ELF file\n").unwrap();
    let stripped = dir.path().join("stripped.elf");
    std::fs::write(&stripped, TestElf::new().without_symtab().bytes()).unwrap();
    let missing = dir.path().join("missing.elf");
    let rows = [
        (not_elf.to_str().unwrap().to_owned(), "not_elf"),
        (stripped.to_str().unwrap().to_owned(), "no_symbol_table"),
        (missing.to_str().unwrap().to_owned(), "unreadable_file"),
        (
            elf_with(dir.path(), "other.elf", &["tick_count"]),
            "no_symbol",
        ),
        (
            elf_with_symbols(
                dir.path(),
                "unplaced.elf",
                &[
                    (CONTROL_BLOCK, 0x2000_0000, SHN_UNDEF),
                    (CONTROL_BLOCK, 0x2000_0400, SHN_ABS),
                ],
            ),
            "no_symbol",
        ),
    ];
    let id = "sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e";
    for (elf, name) in rows {
        let output = opi(&["rtt", "--session", id, "--elf", &elf], &CLOSED);
        assert_eq!(output.status.code(), Some(2), "{name}: {output:?}");
        assert!(output.stdout.is_empty(), "{name}: {output:?}");
        assert!(stderr(&output).contains(&elf), "{name}: {output:?}");

        let output = opi(&["--json", "rtt", "--session", id, "--elf", &elf], &CLOSED);
        assert_eq!(output.status.code(), Some(2), "{name}: {output:?}");
        assert_eq!(document(&output)["error"]["name"], name, "{output:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_session_ends_the_run_cleanly_and_soon() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let mut run = Run::start(
        &url,
        &["--json", "--session", &id.to_string(), "--from", "oldest"],
    );
    run.until("\"tick 2\"");
    owner.session(id).detach().await.unwrap();
    let ended = run.ended_within(CLOSE_END).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let last = json_lines(&ended.stdout).pop().unwrap();
    assert_eq!(
        last["result"],
        json!({"ended": "session_closed", "next": 21, "lost": 0}),
        "{last}"
    );
    owner.close().await;
    hub.shutdown().await;
}

/// RTT run warns once without budgets (two connections), none with
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_rtt_run_warns_once_against_a_hub_without_budgets_and_never_with_them() {
    let id = "sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e";
    for budgets in [false, true] {
        let url = scripted_hub(
            budgets,
            vec![
                ("rtt.subscribe", rtt_subscribed()),
                ("rtt.read", rtt_text("tick 0\n", 7)),
                ("rtt.read", unknown_session()),
            ],
        )
        .await;
        let output = opi_at(
            &url,
            &["--json", "rtt", "--session", id, "--from", "oldest"],
        )
        .await;
        assert!(
            stdout(&output).contains("tick 0"),
            "budgets {budgets}: {output:?}"
        );
        assert_eq!(
            warnings(&output),
            usize::from(!budgets),
            "budgets {budgets}: {output:?}"
        );
    }
}

/// Clean opi-hub stop closes sessions first: `session_closed`, exit 0
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_stopping_ends_session_closed_exit_0_with_and_without_input() {
    for input in [false, true] {
        let (hub, url) = rtt_hub().await;
        let id = unowned_session(&url, TARGET, None, false).await;
        let id = id.to_string();
        let args = vec!["--json", "--session", &id, "--from", "oldest"];
        let mut run = Run::input(&url, args, input);
        run.until("\"tick 2\"");
        hub.shutdown().await;
        let ended = run.ended_within(LINE_BOUND).await;
        assert_eq!(ended.code, Some(0), "input {input}: {}", ended.stderr);
        let last = json_lines(&ended.stdout).pop().unwrap();
        assert_eq!(last["ok"], true, "{last}");
        assert_eq!(last["result"]["ended"], "session_closed", "{last}");
    }
}

/// Connection dropped with no session end exits 3
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_drops_with_no_session_end_exits_3_connection_closed() {
    let url = scripted_hub(
        true,
        vec![
            ("rtt.subscribe", rtt_subscribed()),
            ("rtt.read", rtt_text("tick 0\n", 7)),
            ("rtt.read", Value::Null),
        ],
    )
    .await;
    let id = "sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e";
    let output = opi_at(
        &url,
        &["--json", "rtt", "--session", id, "--from", "oldest"],
    )
    .await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let last = json_lines(&stdout(&output)).pop().unwrap();
    assert_eq!(last["ok"], false, "{last}");
    assert_eq!(last["error"]["name"], "connection_closed", "{last}");
    // Dropped connection, not a null result that fails to decode
    assert_eq!(
        last["error"]["message"],
        "RTT reading stopped: the connection to opi-hub was lost: it closed, or the hub answered \
         nothing for 60 s: the connection is closed",
        "{last}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_the_only_subscriber_ends_the_next_subscribe_attaches_again() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let mut run = Run::start(&url, &["--session", &id.to_string(), "--from", "oldest"]);
    run.until("tick 2\n");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    // The run held epoch 1, the hub saw its leave
    assert_eq!(subscribe(&owner, id).await.unwrap(), 2);
    owner.close().await;
    hub.shutdown().await;
}

/// Flood rate of the stall tests in bytes a second, the pipe size
///
/// Under half the hub up 0 drain, so a loaded hub still keeps up
const STALL_FLOOD_RATE: usize = PIPE_BYTES;
/// opi-hub status poll of the stall tests, so up 0 drains often
const STALL_POLL: Duration = Duration::from_millis(20);
/// Flood line length of the scripted worker (number, filler, newline)
const FLOOD_LINE: usize = 64;

/// Flood opi-hub with the stall liveness and a worker command log
async fn flood_hub(log: &Path) -> (HubServerTask, String) {
    let rate = STALL_FLOOD_RATE.to_string();
    let args = [
        "rtt-flood",
        "--rtt-rate",
        &rate,
        "--command-log",
        log.to_str().unwrap(),
    ];
    let hub = stall_hub(worker_config(scripted_worker(), &args), Some(STALL_POLL)).await;
    let url = url_of(&hub);
    (hub, url)
}

fn rtt_writes(log: &Path) -> usize {
    log_lines(log)
        .iter()
        .filter(|line| *line == "rtt_write")
        .count()
}

/// Up 0 next offset the hub holds now, read by a subscribed client
async fn ring_next(client: &Client, id: SessionId) -> u64 {
    let params = RttReadParams {
        session_id: id,
        channel: 0,
        from: RttFrom::Word(RttFromWord::Latest),
        max_bytes: RttReadLimit::new(1).unwrap(),
        wait_ms: RttWaitMs::new(0).unwrap(),
        idle_ms: None,
    };
    client.call::<RttRead>(params).await.unwrap().next
}

/// Flood number of a whole flood line, None for a cut line
fn flood_number(text: &str) -> Option<u64> {
    if text.len() != FLOOD_LINE - 1 {
        return None;
    }
    text.split(' ').next()?.parse().ok()
}

/// Check channel lines in order, every gap counted, lost bytes out
///
/// Line cut by counted loss has no newline, next offset one less
fn assert_no_uncounted_gap(lines: &[Value]) -> u64 {
    let mut end: Option<(u64, u64)> = None;
    let mut number: Option<u64> = None;
    let mut pending = 0;
    let mut lost = 0;
    for line in lines {
        if let Some(count) = line.get("lost").and_then(Value::as_u64) {
            pending += count;
            lost += count;
            number = None;
            continue;
        }
        let (Some(offset), Some(text)) = (line["offset"].as_u64(), line["text"].as_str()) else {
            panic!("not a channel line: {line}");
        };
        if let Some((whole, cut)) = end {
            let fits = offset == whole + pending || (pending > 0 && offset == cut + pending);
            assert!(
                fits,
                "offset {offset} after line end {whole} with {pending} counted lost: {line}"
            );
        }
        let length = text.len() as u64;
        end = Some((offset + length + 1, offset + length));
        if let Some(now) = flood_number(text) {
            if let Some(before) = number {
                assert_eq!(
                    now,
                    before + 1,
                    "flood line skipped with nothing lost: {line}"
                );
            }
            number = Some(now);
        } else {
            number = None;
        }
        pending = 0;
    }
    lost
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_run_keeps_control_and_both_connections_through_a_stalled_stdout() {
    let log_dir = temp_dir();
    let log = log_dir.path().join("commands.log");
    let (hub, url) = flood_hub(&log).await;
    let id = unowned_session(&url, TARGET, None, false).await;
    let observer = client(&url, "observer").await;
    subscribe(&observer, id).await.unwrap();
    let id_text = id.to_string();
    let args = [
        "--hub",
        &url,
        "rtt",
        "--json",
        "--session",
        &id_text,
        "--from",
        "oldest",
        "--input",
    ];
    let mut run = Stalled::start(&args, true, true);
    run.until("a flood line", |out| out.contains(&b'\n'));
    let owner = controller(&observer, id).await;
    assert!(owner.is_some(), "--input took control");

    let before = ring_next(&observer, id).await;
    run.stall();
    let stalled = Instant::now();
    let writes = rtt_writes(&log);
    tokio::time::sleep(STALL / 3).await;
    run.write(b"during the stall\n");
    while rtt_writes(&log) == writes {
        assert!(
            stalled.elapsed() < STALL,
            "stdin written during the stall never reached the worker"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(STALL.saturating_sub(stalled.elapsed())).await;
    assert!(
        run.running(),
        "opi rtt ended during the stall: {}",
        run.stderr()
    );
    assert_eq!(
        controller(&observer, id).await,
        owner,
        "the writer connection lost control during the stall"
    );
    let next = ring_next(&observer, id).await;
    run.resume();
    run.until_line("bytes the Hub took after the stall", |line| {
        serde_json::from_str::<Value>(line)
            .is_ok_and(|line| line["offset"].as_u64().is_some_and(|offset| offset >= next))
    });
    assert_eq!(
        controller(&observer, id).await,
        owner,
        "control changed after the stall"
    );
    run.interrupt();
    let ended = run.ended(BOUND);
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let mut lines = json_lines(&ended.stdout());
    let last = lines.pop().unwrap();
    assert_eq!(last["result"]["ended"], "interrupted", "{last}");
    assert!(
        next - before > PIPE_BYTES as u64,
        "the flood wrote {} bytes during the stall, not more than the pipe holds",
        next - before
    );
    let counted = assert_no_uncounted_gap(&lines);
    assert_eq!(last["result"]["lost"].as_u64(), Some(counted), "{last}");
    eprintln!(
        "stall run: {} bytes flooded during the stall, {counted} bytes counted lost",
        next - before
    );
    observer.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_closing_stdout_ends_the_run_stdout_closed() {
    let log_dir = temp_dir();
    let (hub, url) = flood_hub(&log_dir.path().join("commands.log")).await;
    let id = unowned_session(&url, TARGET, None, false).await;
    let data = temp_dir();
    let id_text = id.to_string();
    let args = [
        "--hub",
        &url,
        "rtt",
        "--session",
        &id_text,
        "--from",
        "oldest",
    ];
    let vars = [("OPI_HUB_DATA_DIR".to_owned(), OsString::from(data.path()))];
    let mut child = command(Path::new(env!("CARGO_BIN_EXE_opi")), &args, &vars)
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut first = [0; 64];
    tokio::task::block_in_place(|| stdout.read_exact(&mut first)).unwrap();
    // Reader leaves as head -c does, the flood keeps writing
    drop(stdout);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > LINE_BOUND {
            let _ = child.kill();
            let _ = child.wait();
            panic!("opi rtt still ran {LINE_BOUND:?} after its reader left");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("rtt ended: stdout_closed"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    hub.shutdown().await;
}

/// A read cut by a hub stop ends the run ok, with cause, no release
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_in_flight_at_a_hub_stop_ends_hub_stopped_exit_0_with_the_cause() {
    let stop_note = format!("opi-hub stopped: {RTT_STOP_CAUSE}");
    for input in [false, true] {
        let (url, requests) = stopping_rtt_hub().await;
        let args = OLDEST.to_vec();
        let mut run = Run::input(&url, args, input);
        let ended = run.ended_within(LINE_BOUND).await;
        assert_eq!(ended.code, Some(0), "input {input}: {}", ended.stderr);
        assert!(ended.stdout.contains("tick 0"), "{}", ended.stdout);
        let last = json_lines(&ended.stdout).pop().unwrap();
        assert_eq!(last["ok"], true, "{last}");
        assert_eq!(last["result"]["ended"], "hub_stopped", "{last}");
        assert_eq!(last["result"]["cause"], RTT_STOP_CAUSE, "{last}");
        assert!(ended.stderr.contains(&stop_note), "{}", ended.stderr);
        assert!(!ended.stderr.contains("not released"), "{}", ended.stderr);
        let methods = methods(&requests);
        assert_not_released(&methods);
        assert_eq!(
            input,
            methods
                .iter()
                .any(|method| method == "session.acquire_control"),
            "{methods:?}"
        );
    }

    let (url, _) = stopping_rtt_hub().await;
    let words = ["rtt", "--session", STUB_SESSION, "--from", "oldest"];
    let output = opi_at(&url, &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(stderr(&output).contains(&stop_note), "{output:?}");
    assert!(
        stderr(&output).contains("rtt ended: hub_stopped (next 7)"),
        "{output:?}"
    );
}

/// Rtt run held at the count-th request of method, then interrupted
///
/// How it ended and the methods the hub saw
async fn interrupted_at(
    answers: Vec<(&'static str, Value)>,
    words: &[&str],
    method: &str,
    count: usize,
) -> (Ended, Vec<String>) {
    let (url, requests) = recording_hub(true, answers).await;
    let mut args = vec!["--json"];
    args.extend_from_slice(words);
    let mut run = Run::start(&url, &args);
    requested(&requests, method, count).await;
    let ended = run.interrupt(SIGNAL_MARGIN).await;
    (ended, methods(&requests))
}

/// Exit 0 with the interrupted document of a run no read answered
fn assert_cut(ended: &Ended) {
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let lines = json_lines(&ended.stdout);
    let last = lines.last().unwrap();
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(
        last["result"],
        json!({"ended": "interrupted", "next": null, "lost": 0}),
        "{last}"
    );
}

/// Release asked after acquire, so on the open writer connection
fn assert_released(methods: &[String]) {
    let at = |name: &str| methods.iter().position(|method| method == name);
    let (Some(acquired), Some(released)) =
        (at("session.acquire_control"), at("session.release_control"))
    else {
        panic!("no acquire and release: {methods:?}");
    };
    assert!(acquired < released, "{methods:?}");
}

/// No release was asked
fn assert_not_released(methods: &[String]) {
    assert!(
        !methods
            .iter()
            .any(|method| method == "session.release_control"),
        "{methods:?}"
    );
}

/// Control granted and released, other answers as given
fn with_control(mut answers: Vec<(&'static str, Value)>) -> Vec<(&'static str, Value)> {
    answers.extend(control_answers());
    answers
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_input_run_interrupted_while_subscribing_releases_control_then_ends_interrupted() {
    let answers = with_control(vec![("rtt.subscribe", unanswered())]);
    let words = ["--session", STUB_SESSION, "--input"];
    let (ended, methods) = interrupted_at(answers, &words, "rtt.subscribe", 1).await;
    assert_cut(&ended);
    assert_released(&methods);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_input_run_interrupted_while_acquiring_control_sends_no_release() {
    let answers = vec![("session.acquire_control", unanswered())];
    let words = ["--session", STUB_SESSION, "--input"];
    let (ended, methods) = interrupted_at(answers, &words, "session.acquire_control", 1).await;
    assert_cut(&ended);
    assert_not_released(&methods);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_latest_run_interrupted_before_its_first_read_ends_interrupted() {
    let answers = vec![
        ("rtt.subscribe", rtt_subscribed()),
        ("rtt.read", unanswered()),
    ];
    let words = ["--session", STUB_SESSION];
    let (ended, _) = interrupted_at(answers, &words, "rtt.read", 1).await;
    assert_cut(&ended);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_rtt_run_interrupted_while_connecting_ends_interrupted() {
    let answers = vec![("hub.negotiate", unanswered())];
    let words = ["--session", STUB_SESSION];
    let (ended, _) = interrupted_at(answers, &words, "hub.negotiate", 1).await;
    assert_cut(&ended);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_rtt_run_interrupted_while_picking_its_session_ends_interrupted() {
    let answers = vec![("session.list", unanswered())];
    let (ended, _) = interrupted_at(answers, &[], "session.list", 1).await;
    assert_cut(&ended);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_input_run_interrupted_while_its_reader_connects_releases_control() {
    // Writer connects, the reader connect is held
    let answers = with_control(vec![
        ("hub.negotiate", json!({"result": accepted()})),
        ("hub.negotiate", unanswered()),
    ]);
    let words = ["--session", STUB_SESSION, "--input"];
    let (ended, methods) = interrupted_at(answers, &words, "hub.negotiate", 2).await;
    assert_cut(&ended);
    assert_released(&methods);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_ends_an_rtt_run_interrupted() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let mut run = Run::start(&url, &["--session", &id.to_string(), "--from", "oldest"]);
    assert_eq!(run.until("tick 2\n"), TICKS);
    let ended = run.signalled(common::terminate, SIGNAL_MARGIN).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert!(
        ended.stderr.contains("rtt ended: interrupted (next 21)"),
        "{}",
        ended.stderr
    );
    owner.close().await;
    hub.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_rtt_run_whose_pipe_reader_leaves_ends_without_printing() {
    let empty = json!({"result": {"text": "", "next": 0, "lost": 0, "epoch": 1,
        "stopped": "idle", "attached": true}});
    let answers = vec![("rtt.subscribe", rtt_subscribed()), ("rtt.read", empty)];
    let (url, requests) = recording_hub(true, answers).await;
    let args = ["--hub", &url, "rtt", "--session", STUB_SESSION];
    let (mut child, _data) = common::spawn(&args);
    let stdout = child.stdout.take().unwrap();
    requested(&requests, "rtt.read", 1).await;
    // Reader leaves on a silent channel, nothing was printed
    drop(stdout);
    let exit = common::ended_within(&mut child, common::END_BOUND, "opi rtt").await;
    assert_eq!(exit, Some(0));
}

/// Past the 60 s read cap plus one slow read, test bound
const CAP_BOUND: Duration = Duration::from_mins(2);
/// One slow read (the read client bound, about 26 s) plus margin
const SLOW_READ_BOUND: Duration = Duration::from_secs(45);
/// Start of the lost-connection message of rtt
const RTT_LOST: &str = "RTT reading stopped: the connection to opi-hub was lost";
/// Slow-read note on stderr
const SLOW_READ: &str = "an RTT read got no answer in time; reading again from the same byte";
/// JSON run of the stub session from the oldest byte
const OLDEST: [&str; 5] = ["--json", "--session", STUB_SESSION, "--from", "oldest"];

/// Subscribe answer, then RTT read answers in turn, last one stays
fn reads(answers: impl IntoIterator<Item = Value>) -> Vec<(&'static str, Value)> {
    let mut script = vec![("rtt.subscribe", rtt_subscribed())];
    script.extend(answers.into_iter().map(|answer| ("rtt.read", answer)));
    script
}

/// One line of text, then the read refused as given
fn text_then(refusal: Value) -> Vec<(&'static str, Value)> {
    reads([rtt_text("tick 0\n", 7), refusal])
}

/// End document of a run closed after the one line of text
fn closed_after_text() -> Value {
    json!({"ended": "session_closed", "next": 7, "lost": 0})
}

/// Run from oldest byte on a fresh scripted hub, read then refusal
async fn refused_run(refusal: Value, json_lines: bool) -> Output {
    let url = scripted_hub(true, text_then(refusal)).await;
    let skip = usize::from(!json_lines);
    let mut words = vec!["rtt"];
    words.extend_from_slice(&OLDEST[skip..]);
    opi_at(&url, &words).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_session_ends_the_run_session_closed_exit_0() {
    let output = refused_run(session_detached(), true).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let last = json_lines(&stdout(&output)).pop().unwrap();
    assert_eq!(last["ok"], true, "{last}");
    assert_eq!(last["result"], closed_after_text(), "{last}");

    let output = refused_run(session_detached(), false).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "tick 0\n", "{output:?}");
    assert_eq!(
        stderr(&output),
        "rtt ended: session_closed (next 7)\n",
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_stop_word_still_prints_the_text() {
    let script = reads([
        rtt_text_stopped("tick 0\n", 7, "synthetic"),
        session_detached(),
    ]);
    let url = scripted_hub(true, script).await;
    let output = opi_at(&url, &[&["rtt"][..], &OLDEST[1..]].concat()).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "tick 0\n", "{output:?}");
    assert_eq!(
        stderr(&output),
        "rtt ended: session_closed (next 7)\n",
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_session_ends_an_input_run_with_no_release() {
    let (url, requests) = recording_hub(true, with_control(text_then(session_detached()))).await;
    let mut run = Run::input(&url, OLDEST.to_vec(), true);
    let ended = run.ended_within(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert!(ended.stderr.is_empty(), "{}", ended.stderr);
    let last = json_lines(&ended.stdout).pop().unwrap();
    assert_eq!(last["result"], closed_after_text(), "{last}");
    let methods = methods(&requests);
    let seen = |name: &str| methods.contains(&name.to_owned());
    assert!(seen("session.acquire_control"), "{methods:?}");
    assert_not_released(&methods);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_state_refusal_keeps_its_exit_and_reason() {
    let refusal = state_refusal("rtt_not_subscribed", "fix_request");
    let output = refused_run(refusal, true).await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    let last = json_lines(&stdout(&output)).pop().unwrap();
    assert_eq!(last["ok"], false, "{last}");
    assert_eq!(last["error"]["code"], -32012, "{last}");
    assert_eq!(last["error"]["reason"], "rtt_not_subscribed", "{last}");
}

/// `from` of every RTT read the stub saw, in order
fn read_cursors(requests: &Requests) -> Vec<Value> {
    params_of(requests, "rtt.read")
        .into_iter()
        .map(|params| params["from"].clone())
        .collect()
}

/// Still running, then Ctrl-C ends it exit 0
async fn interrupted_while_running(run: &mut Run) -> Ended {
    assert!(run.running());
    let ended = run.interrupt(SIGNAL_MARGIN).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    ended
}

/// Exactly one slow-read note on stderr
fn assert_one_slow_read(ended: &Ended) {
    let notes = ended.stderr.matches(SLOW_READ).count();
    assert_eq!(notes, 1, "{}", ended.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_pin_read_is_read_again_and_the_run_goes_on() {
    let answers = reads([unanswered(), rtt_text("tick 1\n", 14), unanswered()]);
    let (url, requests) = recording_hub(true, answers).await;
    let mut run = Run::start(&url, &OLDEST[..3]);
    run.until_within("tick 1", SLOW_READ_BOUND);
    let cursors = read_cursors(&requests);
    assert_eq!(cursors[0], cursors[1], "{cursors:?}");
    assert_one_slow_read(&interrupted_while_running(&mut run).await);
}

/// Reads: text at once, then one slow read, then more text
fn text_after_a_slow_read() -> Vec<(&'static str, Value)> {
    reads([
        rtt_text("tick 0\n", 7),
        unanswered(),
        rtt_text("tick 1\n", 14),
        unanswered(),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_loop_read_is_read_again_from_the_same_byte() {
    let (url, requests) = recording_hub(true, text_after_a_slow_read()).await;
    let mut run = Run::start(&url, &OLDEST);
    let text = run.until_within("tick 1", SLOW_READ_BOUND);
    let lines = json_lines(&text);
    assert_eq!(lines[0], text_line(0, "tick 0"), "{text}");
    assert_eq!(lines[1], text_line(7, "tick 1"), "{text}");
    let cursors = read_cursors(&requests);
    assert_eq!(cursors[1], cursors[2], "{cursors:?}");
    assert_ne!(cursors[0], cursors[1], "{cursors:?}");
    assert_one_slow_read(&interrupted_while_running(&mut run).await);
}

/// Exit 3 `connection_closed` with the lost-connection text
fn assert_lost(ended: &Ended) {
    assert_eq!(ended.code, Some(3), "{}", ended.stderr);
    let last = json_lines(&ended.stdout).pop().unwrap();
    assert_eq!(last["ok"], false, "{last}");
    assert_eq!(last["error"]["name"], "connection_closed", "{last}");
    let message = last["error"]["message"].as_str().unwrap();
    assert!(message.starts_with(RTT_LOST), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_that_pings_but_answers_no_read_ends_exit_3_after_60_s() {
    let (url, _) = pinging_hub(reads([unanswered()])).await;
    let ended = Run::start(&url, &OLDEST).ended_within(CAP_BOUND).await;
    assert_lost(&ended);
    // Not the first slow read: the cap is past one read bound
    let notes = ended.stderr.matches(SLOW_READ).count();
    assert!(notes >= 2, "{}", ended.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_answered_inside_the_cap_window_restarts_it() {
    // Two slow reads, answer at about 52 s, slow one to about 78 s
    let answers = reads([
        unanswered(),
        unanswered(),
        rtt_text("tick 0\n", 7),
        unanswered(),
    ]);
    let (url, requests) = pinging_hub(answers).await;
    let mut run = Run::start(&url, &OLDEST);
    // The retry after the third slow read, past 60 s from the subscribe
    requested_within(&requests, "rtt.read", 5, CAP_BOUND).await;
    interrupted_while_running(&mut run).await;
}

/// Stdout held this long past last answer, over cap less one read
const STDOUT_PAUSE: Duration = Duration::from_secs(40);
/// No further read within this, so the run waits on stdout
const BLOCKED_CHECK: Duration = Duration::from_secs(2);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_stdout_then_one_slow_read_does_not_end_the_run() {
    // A text past the pipe holds the writer, the queue then fills, and
    // the send of the last answered read waits on stdout
    let big = "x".repeat(PIPE_BYTES + 32_768);
    let mut answers = vec![rtt_text(&big, big.len() as u64)];
    let small =
        (0..=QUEUE_BATCHES).map(|index| rtt_text("tick\n", (big.len() + 5 * (index + 1)) as u64));
    answers.extend(small);
    answers.push(unanswered());
    let answered = answers.len() - 1;
    let (url, requests) = pinging_hub(reads(answers)).await;
    let args = [
        "--hub",
        &url,
        "rtt",
        "--session",
        STUB_SESSION,
        "--from",
        "oldest",
    ];
    let mut run = Stalled::start(&args, false, false);
    requested_within(&requests, "rtt.read", answered, LINE_BOUND).await;
    tokio::time::sleep(BLOCKED_CHECK).await;
    // The run waits in the send of the last answer, no read in flight
    assert_eq!(read_cursors(&requests).len(), answered);
    tokio::time::sleep(STDOUT_PAUSE).await;
    run.resume();
    // The retry after one slow read: the paused time did not count
    requested_within(&requests, "rtt.read", answered + 2, SLOW_READ_BOUND).await;
    assert!(run.running(), "{}", run.stderr());
    run.interrupt();
    assert_eq!(run.ended(SIGNAL_MARGIN).code, Some(0));
}

/// Reads from this one on wait behind a full output queue, well past the
/// short queue that still allows idle 1
const STALLED_FROM: usize = 24;

// a stdout that is not read fills the output queue, and the reads then send
// no idle; once stdout reads again, the reads get idle 1 back
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_stdout_reads_without_idle_and_gets_idle_1_back_when_it_drains() {
    // A text past the pipe holds the writer, then every answer queues
    let big = "x".repeat(PIPE_BYTES + 32_768);
    let tick = |index: usize| rtt_text("tick\n", (big.len() + 5 * (index + 1)) as u64);
    let mut answers = vec![rtt_text(&big, big.len() as u64)];
    answers.extend((0..=QUEUE_BATCHES).map(tick));
    let stalled = answers.len();
    // The read sent as stdout resumes is slow: its resend, seconds later,
    // finds the queue drained, and so does the read after it
    answers.extend([unanswered(), tick(QUEUE_BATCHES + 1), unanswered()]);
    let (url, requests) = pinging_hub(reads(answers.clone())).await;
    let args = [
        "--hub",
        &url,
        "rtt",
        "--session",
        STUB_SESSION,
        "--from",
        "oldest",
    ];
    let mut run = Stalled::start(&args, false, false);
    requested_within(&requests, "rtt.read", stalled, LINE_BOUND).await;
    tokio::time::sleep(BLOCKED_CHECK).await;
    let reads = params_of(&requests, "rtt.read");
    assert_eq!(reads.len(), stalled, "the run went on past a full queue");
    assert_follow_on(&reads[0]);
    for read in &reads[STALLED_FROM..] {
        assert_eq!(read["wait_ms"], READ_WAIT_MS, "{read}");
        assert!(read.get("idle_ms").is_none(), "{read}");
    }

    run.resume();
    requested_within(&requests, "rtt.read", answers.len(), SLOW_READ_BOUND).await;
    let reads = params_of(&requests, "rtt.read");
    assert_follow_on(reads.last().unwrap());
    run.interrupt();
    assert_eq!(run.ended(SIGNAL_MARGIN).code, Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_hub_ends_rtt_exit_3_connection_closed_naming_close_or_silence() {
    let url = scripted_hub(true, reads([unanswered()])).await;
    assert_lost(&Run::start(&url, &OLDEST).ended_within(CAP_BOUND).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_result_that_does_not_read_exits_3_bad_result() {
    let url = scripted_hub(true, reads([json!({"result": 5})])).await;
    let ended = Run::start(&url, &OLDEST).ended_within(LINE_BOUND).await;
    assert_eq!(ended.code, Some(3), "{}", ended.stderr);
    let last = json_lines(&ended.stdout).pop().unwrap();
    assert_eq!(last["error"]["name"], "bad_result", "{last}");
}

/// Input run whose writes get answer, else refused as unknown method,
/// ended by Ctrl-C once tick 1 shows
async fn input_stopped_run(write: Option<Value>, json: bool) -> (Ended, Vec<String>, String) {
    let mut answers = with_control(text_after_a_slow_read());
    answers.extend(write.map(|write| ("rtt.write", write)));
    let (url, requests) = recording_hub(true, answers).await;
    let mut words = OLDEST[usize::from(!json)..].to_vec();
    words.push("--input");
    let mut run = Run::with_stdin(&url, &words);
    run.write(b"ping\n");
    let text = run.until_within("tick 1", SLOW_READ_BOUND);
    let ended = interrupted_while_running(&mut run).await;
    (ended, methods(&requests), text)
}

/// The `opi-cli.input_stopped` line, printed before tick 1
fn input_stopped_line(text: &str) -> Value {
    let lines = json_lines(text);
    let at = |wanted: &dyn Fn(&Value) -> bool| lines.iter().position(wanted).unwrap();
    let stopped = at(&|line| line["method"] == "opi-cli.input_stopped");
    assert!(stopped < at(&|line| line["text"] == "tick 1"), "{text}");
    lines[stopped].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_down_channel_stops_the_input_and_reading_goes_on() {
    let none_taken = json!({"result": {"channel": 0, "bytes_written": 0}});
    let (ended, methods, text) = input_stopped_run(Some(none_taken), true).await;
    let line = input_stopped_line(&text);
    assert_eq!(line["params"]["name"], "timeout", "{line}");
    assert_released(&methods);
    assert!(!ended.stderr.contains("not released"), "{}", ended.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_write_stops_the_input_with_its_name_and_reading_goes_on() {
    let (ended, methods, _) = input_stopped_run(None, false).await;
    let note = "input stopped: ";
    assert!(ended.stderr.contains(note), "{}", ended.stderr);
    let named = "(method_not_found); still reading";
    assert!(ended.stderr.contains(named), "{}", ended.stderr);
    // Stdout holds target bytes only
    assert_eq!(ended.stdout, "tick 0\ntick 1\n");
    assert_released(&methods);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_whose_connection_drops_stops_the_input_with_outcome_unknown_and_no_release() {
    let (ended, methods, text) = input_stopped_run(Some(Value::Null), true).await;
    let line = input_stopped_line(&text);
    assert_eq!(line["params"]["name"], "outcome_unknown", "{line}");
    assert_not_released(&methods);
    assert!(!ended.stderr.contains("not released"), "{}", ended.stderr);
}
