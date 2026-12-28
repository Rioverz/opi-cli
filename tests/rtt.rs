//! opi rtt against in-process opi-hub with the scripted RTT target

mod common;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Output};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::hub::{
    RTT_STOP_CAUSE, Requests, STUB_SESSION, TARGET, accepted, channel_hub, client, code,
    connections_of, control_answers, controller, late, log_lines, methods, opi_at, owned,
    params_of, pinging_hub, polling_hub, polling_hub_with, quiet, recording_hub, requested,
    requested_within, rtt_hub, rtt_subscribed, rtt_text, rtt_text_stopped, scripted_hub,
    scripted_worker, session_detached, state_refusal, stderr, stdout, stopping_rtt_hub, unanswered,
    unknown_session, unowned_session, url_of, warnings, worker_config,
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
            raw: false,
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
            raw: false,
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
        raw: false,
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stdout_that_cannot_be_written_is_no_reader_that_left() {
    let log_dir = temp_dir();
    let (hub, url) = flood_hub(&log_dir.path().join("commands.log")).await;
    let id = unowned_session(&url, TARGET, None, false).await.to_string();
    let words = ["--hub", &url, "rtt", "--session", &id, "--from", "oldest"];
    assert_eq!(common::told_on_a_full_disk(&words).await, Some(2));
    assert_eq!(common::exit_with_both_streams_full(&words).await, Some(2));
    hub.shutdown().await;
}

/// The end document is the only write; a run that failed keeps its exit
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_document_that_cannot_be_written_is_told() {
    for (until, exit) in [(&[][..], 2), (&["--until", "PASS"], 7)] {
        let url = scripted_hub(true, reads([unanswered()])).await;
        let words = ["--json", "--hub", &url, "rtt", "--timeout", SHORT_LIMIT];
        let words = [&words[..], &OLDEST[1..], until].concat();
        assert_eq!(common::told_on_a_full_disk(&words).await, Some(exit));
    }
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

/// Read answer with the bytes given in base64, its text as opi-hub makes it
fn raw_reply(data: &str, text: &str, next: u64, lost: u64, epoch: u64) -> Value {
    json!({"result": {"text": text, "next": next, "lost": lost, "epoch": epoch,
        "stopped": "idle", "attached": true, "data": data}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_writes_the_bytes_unchanged_and_everything_else_to_stderr() {
    // One character cut by the end of the first read
    let script = reads([
        raw_reply("AAr/4oI=", "\0\n\u{fffd}", 5, 0, 1),
        raw_reply("rA0A", "\u{fffd}\r\0", 11, 3, 1),
        raw_reply("/w==", "\u{fffd}", 1, 0, 2),
        session_detached(),
    ]);
    let (url, requests) = recording_hub(true, script).await;
    let output = opi_at(&url, &[&["rtt", "--raw"][..], &OLDEST[1..]].concat()).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"\x00\x0a\xff\xe2\x82\xac\x0d\x00\xff");
    assert_eq!(
        stderr(&output),
        "opi: note: 3 bytes lost on RTT channel 0\n\
         opi: note: RTT reading started again (epoch 2)\n\
         rtt ended: session_closed (next 1)\n"
    );
    let asked = params_of(&requests, "rtt.read");
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert!(asked.iter().all(|read| read["raw"] == true), "{asked:?}");
}

/// The same channel twice is one channel, a time limit cuts no bytes
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_reads_a_repeated_channel_once_and_ends_at_its_timeout() {
    let answers = vec![raw_reply("AP8=", "\0\u{fffd}", 2, 0, 1), unanswered()];
    let words = ["--raw", "--channel", "0", "--channel", "0"];
    let words = [&words[..], &["--timeout", SHORT_LIMIT]].concat();
    let output = bounded_run(answers, false, &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"\x00\xff");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_prints_the_bytes_opi_hub_kept() {
    let (hub, url) = rtt_hub().await;
    let id = unowned_session(&url, TARGET, None, false).await.to_string();
    // The scripted target echoes down channel 0 on up channel 1
    let words = ["--raw", "--channel", "1", "--input", "--down-channel", "0"];
    let mut run = Run::with_stdin(&url, &[&["--session", &id][..], &words].concat());
    let bytes = b"\x00\xff\xe2\x82\xac\r\x80end\n";
    run.write(bytes);
    run.until("end\n");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(run.out, bytes);
    hub.shutdown().await;
}

/// An older opi-hub refuses a member it does not know
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_without_raw_does_not_name_it() {
    let (url, requests) = recording_hub(true, text_then(session_detached())).await;
    let output = opi_at(&url, &[&["rtt"][..], &OLDEST[1..]].concat()).await;
    assert_eq!(stdout(&output), "tick 0\n", "{output:?}");
    let asked = params_of(&requests, "rtt.read");
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(
        asked.iter().all(|read| read.get("raw").is_none()),
        "{asked:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_with_a_flag_that_would_change_the_bytes_is_refused_before_any_hub_contact() {
    let json = "--raw writes bytes, so it cannot be used with --json";
    let several = "--raw reads one channel, so give one --channel";
    let (url, requests) = recording_hub(true, text_then(session_detached())).await;
    for (words, told) in [
        (&["--json", "rtt", "--raw"][..], json),
        (&["rtt", "--raw", "--json"], json),
        (
            &["rtt", "--raw", "--channel", "0", "--channel", "1"],
            several,
        ),
        (&["rtt", "--raw", "--until", "PASS"], "--until"),
        (&["rtt", "--raw", "--list"], "--list"),
    ] {
        let output = opi_at(&url, words).await;
        assert_eq!(code(&output), Some(2), "{words:?}: {output:?}");
        if told == json {
            let last = json_lines(&stdout(&output)).pop().unwrap();
            assert_eq!(last["error"]["name"], "usage", "{last}");
            assert_eq!(last["error"]["message"], told);
        } else {
            assert!(stderr(&output).contains(told), "{words:?}: {output:?}");
        }
    }
    assert!(methods(&requests).is_empty(), "{:?}", methods(&requests));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_raw_answer_without_the_bytes_ends_the_run_and_prints_no_text() {
    let (url, requests) = recording_hub(true, text_then(session_detached())).await;
    let output = opi_at(&url, &[&["rtt", "--raw"][..], &OLDEST[1..]].concat()).await;
    assert_eq!(code(&output), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let told = "opi-hub answered a raw RTT read without the bytes";
    assert!(stderr(&output).contains(told), "{output:?}");
    assert_eq!(params_of(&requests, "rtt.read").len(), 1);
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

/// Deadline of the runs that must reach it, in s
const SHORT_LIMIT: &str = "1.5";
/// The same deadline as a duration, no run may end before it
const SHORT_LIMIT_TIME: Duration = Duration::from_millis(1500);
/// Hang guard of those runs, not a timing claim, under one unanswered read
const SHORT_LIMIT_GUARD: Duration = Duration::from_millis(6500);
/// Deadline of the runs that must end before it, in s
const LONG_LIMIT: &str = "30";
/// Longest text --until takes, in bytes
const LONGEST_UNTIL: usize = 256;

/// Scripted RTT read answer with its epoch and the bytes lost before it
fn rtt_text_at(epoch: u64, lost: u64, text: &str, next: u64) -> Value {
    json!({"result": {"text": text, "next": next, "lost": lost, "epoch": epoch,
        "stopped": "idle", "attached": true}})
}

/// Run on the stub session from the oldest byte, over scripted reads
async fn bounded_run(answers: Vec<Value>, json: bool, words: &[&str]) -> Output {
    let url = scripted_hub(true, reads(answers)).await;
    let start = if json {
        &["--json", "rtt"][..]
    } else {
        &["rtt"]
    };
    let args = [start, &OLDEST[1..], words].concat();
    opi_at(&url, &args).await
}

/// The end document of a run, its `result` or the `data` of its error
fn end_of(text: &str) -> Value {
    let last = json_lines(text).pop().unwrap();
    let member = if last["ok"] == true {
        &last["result"]
    } else {
        &last["error"]["data"]
    };
    member.clone()
}

/// The end document says the text was not seen
fn assert_not_seen(text: &str, wanted: &str) {
    let end = end_of(text);
    assert_eq!(
        end["until"],
        json!({"text": wanted, "found": false}),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_prints_through_the_line_that_holds_the_text_then_exits_0() {
    // The hub answers nothing after these reads, so only the match ends the run
    for (name, texts, wanted, printed) in [
        (
            "in one read, more lines after it",
            &["boot\nall PASS 3\nafter\n"][..],
            "PASS",
            "boot\nall PASS 3\n",
        ),
        (
            "split over two reads",
            &["boot\nPA", "SS 3\nafter\n"],
            "PASS",
            "boot\nPASS 3\n",
        ),
        (
            "split over three reads",
            &["P", "AS", "S\nafter\n"],
            "PASS",
            "PASS\n",
        ),
        (
            "the rest of its line in the next read",
            &["PASS", " 3 of 3\nafter\n"],
            "PASS",
            "PASS 3 of 3\n",
        ),
        (
            "a false start right before it",
            &["PAPA", "SS\nafter\n"],
            "PASS",
            "PAPASS\n",
        ),
        (
            "a line end inside the text",
            &["suite A\nPASS 3\nafter\n"],
            "A\nPASS",
            "suite A\nPASS 3\n",
        ),
    ] {
        for json in [false, true] {
            let mut next = 0;
            let mut answers: Vec<Value> = texts
                .iter()
                .map(|text| {
                    next += text.len() as u64;
                    rtt_text(text, next)
                })
                .collect();
            answers.push(unanswered());
            let words = ["--until", wanted, "--timeout", LONG_LIMIT];
            let output = bounded_run(answers, json, &words).await;
            assert_eq!(code(&output), Some(0), "{name}: {output:?}");
            if !json {
                assert_eq!(stdout(&output), printed, "{name}");
                continue;
            }
            let lines = json_lines(&stdout(&output));
            let shown: String = lines[..lines.len() - 1]
                .iter()
                .flat_map(|line| [line["text"].as_str().unwrap(), "\n"])
                .collect();
            assert_eq!(shown, printed, "{name}");
            let end = end_of(&stdout(&output));
            assert_eq!(
                end["until"],
                json!({"text": wanted, "found": true}),
                "{name}"
            );
            assert_eq!(end["timed_out"], false, "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_needs_no_timeout_and_finds_text_printed_later() {
    let later = late(&[], Duration::from_millis(1200), &rtt_text("PASS\n", 12));
    let answers = vec![rtt_text("tick 0\n", 7), later, unanswered()];
    let output = bounded_run(answers, false, &["--until", "PASS"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "tick 0\nPASS\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_match_on_a_line_that_never_ends_still_exits_0() {
    for (name, last, limit) in [
        ("deadline", unanswered(), SHORT_LIMIT),
        ("session closed", session_detached(), LONG_LIMIT),
    ] {
        let answers = vec![rtt_text("boot\nPASS", 9), last];
        let words = ["--until", "PASS", "--timeout", limit];
        let output = bounded_run(answers, true, &words).await;
        assert_eq!(code(&output), Some(0), "{name}: {output:?}");
        let text = stdout(&output);
        assert_eq!(json_lines(&text)[1]["text"], "PASS", "{name}: {text}");
        assert_eq!(end_of(&text)["until"]["found"], true, "{name}: {text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_not_seen_in_time_exits_7_timeout_and_names_the_text_and_the_limit() {
    let quiet = || vec![rtt_text("tick 0\n", 7), unanswered()];
    let words = ["--until", "PASS", "--timeout", SHORT_LIMIT];
    let started = Instant::now();
    let output = bounded_run(quiet(), false, &words).await;
    let took = started.elapsed();
    assert_eq!(code(&output), Some(7), "{output:?}");
    assert!(took >= SHORT_LIMIT_TIME, "ended after {took:?}");
    assert!(took < SHORT_LIMIT_GUARD, "ended after {took:?}");
    assert_eq!(stdout(&output), "tick 0\n");
    let said = "timeout: PASS not seen in 1.5 s";
    assert!(stderr(&output).contains(said), "{}", stderr(&output));

    let output = bounded_run(quiet(), true, &words).await;
    assert_eq!(code(&output), Some(7), "{output:?}");
    let last = json_lines(&stdout(&output)).pop().unwrap();
    assert_eq!(last["ok"], false, "{last}");
    assert_eq!(last["error"]["name"], "timeout", "{last}");
    assert_not_seen(&stdout(&output), "PASS");
    assert_eq!(last["error"]["data"]["timed_out"], true, "{last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_timeout_ends_a_run_whose_target_never_stops_printing() {
    // A line every 100 ms for 10 s
    let line = |index: u64| {
        let text = rtt_text("tick\n", 5 * (index + 1));
        late(&[], Duration::from_millis(100), &text)
    };
    for (words, exit) in [
        (&["--timeout", SHORT_LIMIT][..], 0),
        (&["--timeout", SHORT_LIMIT, "--until", "PASS"], 7),
    ] {
        let started = Instant::now();
        let output = bounded_run((0..100).map(line).collect(), false, words).await;
        let took = started.elapsed();
        assert_eq!(code(&output), Some(exit), "{words:?}: {output:?}");
        assert!(took >= SHORT_LIMIT_TIME, "{words:?}: ended after {took:?}");
        assert!(took < SHORT_LIMIT_GUARD, "{words:?}: ended after {took:?}");
        assert!(stdout(&output).starts_with("tick\ntick\n"), "{output:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timeout_alone_is_a_bounded_capture_that_exits_0() {
    let answers = || vec![rtt_text("tick 0\n", 7), unanswered()];
    let words = ["--timeout", SHORT_LIMIT];
    let started = Instant::now();
    let output = bounded_run(answers(), false, &words).await;
    let took = started.elapsed();
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(took >= SHORT_LIMIT_TIME, "ended after {took:?}");
    assert!(took < SHORT_LIMIT_GUARD, "ended after {took:?}");
    assert_eq!(stdout(&output), "tick 0\n");
    assert!(!stderr(&output).contains("not seen"), "{output:?}");

    let output = bounded_run(answers(), true, &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(end_of(&stdout(&output))["timed_out"], true, "{output:?}");
}

#[test]
fn an_until_text_outside_1_to_256_bytes_is_a_usage_error_before_any_hub_contact() {
    let run = |text: &str| {
        let args = ["rtt", "--session", STUB_SESSION, "--until", text];
        opi(&args, &CLOSED)
    };
    let two_byte = "\u{e9}";
    for text in [
        "x".to_owned(),
        "x".repeat(LONGEST_UNTIL),
        two_byte.repeat(LONGEST_UNTIL / 2),
    ] {
        // Taken, so the run goes on to the hub that is not there
        let output = run(&text);
        assert_eq!(output.status.code(), Some(3), "{text:?}: {output:?}");
    }
    for text in [
        String::new(),
        "x".repeat(LONGEST_UNTIL + 1),
        two_byte.repeat(LONGEST_UNTIL / 2 + 1),
    ] {
        let output = run(&text);
        assert_eq!(output.status.code(), Some(2), "{text:?}: {output:?}");
        assert!(stderr(&output).contains("256"), "{text:?}: {output:?}");
    }
}

#[test]
fn a_timeout_is_a_positive_number_of_seconds_whole_or_decimal() {
    let run = |limit: &str| {
        let limit = format!("--timeout={limit}");
        opi(&["rtt", "--session", STUB_SESSION, &limit], &CLOSED)
    };
    for limit in ["1", "30", "0.5", "2.25"] {
        let output = run(limit);
        assert_eq!(output.status.code(), Some(3), "{limit}: {output:?}");
    }
    for limit in ["0", "0.0", "-1", "", "soon", "inf", "NaN"] {
        let output = run(limit);
        assert_eq!(output.status.code(), Some(2), "{limit}: {output:?}");
        let said = stderr(&output);
        assert!(said.contains("--timeout"), "{limit}: {said}");
        assert!(!said.contains("unexpected argument"), "{limit}: {said}");
    }
}

#[test]
fn until_and_timeout_each_conflict_with_input() {
    for (flag, value) in [("--until", "PASS"), ("--timeout", "5")] {
        let output = opi(&["rtt", "--input", flag, value], &CLOSED);
        assert_eq!(output.status.code(), Some(2), "{flag}: {output:?}");
        let said = stderr(&output);
        assert!(said.contains("cannot be used with"), "{flag}: {said}");
        assert!(said.contains(flag) && said.contains("--input"), "{said}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_searches_kept_text_only_when_the_run_starts_from_it() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    subscribe(&owner, id).await.unwrap();
    filled(&owner, id, 21).await;
    let id = id.to_string();
    let args = ["rtt", "--session", &id, "--until", "tick 1", "--timeout"];

    let latest = opi_at(&url, &[&args[..], &[SHORT_LIMIT]].concat()).await;
    assert_eq!(code(&latest), Some(7), "{latest:?}");
    assert_eq!(stdout(&latest), "", "kept text printed");

    let from_oldest = [&args[..], &[LONG_LIMIT, "--from", "oldest"]].concat();
    let oldest = opi_at(&url, &from_oldest).await;
    assert_eq!(code(&oldest), Some(0), "{oldest:?}");
    assert_eq!(stdout(&oldest), "tick 0\ntick 1\n");
    owner.close().await;
    hub.shutdown().await;
}

/// Run from the oldest byte whose subscribe answers epoch 2
async fn second_epoch_run(answers: Vec<Value>) -> Output {
    let subscribed = json!({"result": {"channel": 0, "channels": [], "epoch": 2}});
    let mut script = vec![("rtt.subscribe", subscribed)];
    script.extend(answers.into_iter().map(|answer| ("rtt.read", answer)));
    let url = scripted_hub(true, script).await;
    let args = [&["--json", "rtt"], &OLDEST[1..]].concat();
    let words = ["--until", "PASS", "--timeout", SHORT_LIMIT];
    opi_at(&url, &[&args[..], &words].concat()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_newer_epoch_than_the_first_text_says_that_reading_started_again() {
    const NOTE: &str = "RTT reading started again (epoch 2)";
    let older = rtt_text_at(1, 0, "old\n", 4);
    let newer = rtt_text_at(2, 0, "new\n", 8);
    // A quiet target answers in the new epoch before it has text
    let quiet = rtt_text_at(2, 0, "", 4);
    for (texts, shown) in [
        (vec![older.clone()], &["old"][..]),
        (
            vec![older.clone(), newer.clone(), newer.clone()],
            &["old", "note", "new", "new"],
        ),
        (
            vec![older.clone(), quiet.clone(), newer],
            &["old", "note", "new"],
        ),
        (vec![older, quiet], &["old", "note"]),
    ] {
        let notes = shown.iter().filter(|item| **item == "note").count();
        for json in [false, true] {
            let mut script = vec![(
                "rtt.subscribe",
                json!({"result": {"channel": 0, "channels": [], "epoch": 2}}),
            )];
            script.extend(texts.iter().map(|text| ("rtt.read", text.clone())));
            script.push(("rtt.read", session_detached()));
            let url = scripted_hub(true, script).await;
            let words = [&["rtt"], &OLDEST[usize::from(!json)..]].concat();
            let output = opi_at(&url, &words).await;
            let (out, said) = (stdout(&output), stderr(&output));
            if json {
                let lines = json_lines(&out);
                let printed: Vec<&str> = lines
                    .iter()
                    .filter_map(|line| {
                        if line["epoch"].is_null() {
                            line["text"].as_str()
                        } else {
                            Some("note")
                        }
                    })
                    .collect();
                assert_eq!(printed, shown, "{out}");
            } else {
                let printed: String = shown
                    .iter()
                    .filter(|item| **item != "note")
                    .flat_map(|item| [*item, "\n"])
                    .collect();
                assert_eq!(out, printed, "{said}");
                assert_eq!(said.matches(NOTE).count(), notes, "{said}");
                assert_eq!(said.contains("epoch"), notes > 0, "{said}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_of_an_epoch_before_the_run_is_no_match() {
    let older = rtt_text_at(1, 0, "PASS old\n", 9);
    let output = second_epoch_run(vec![older.clone(), unanswered()]).await;
    assert_eq!(code(&output), Some(7), "{output:?}");
    assert_not_seen(&stdout(&output), "PASS");

    let current = rtt_text_at(2, 0, "PASS new\n", 18);
    let output = second_epoch_run(vec![older, current, unanswered()]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(stdout(&output).contains("PASS new"), "{output:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_match_never_spans_lost_bytes_or_a_new_epoch_and_the_search_goes_on() {
    for (name, second, third) in [
        (
            "loss",
            rtt_text_at(1, 5, "SS\n", 10),
            rtt_text_at(1, 0, "PASS\n", 15),
        ),
        (
            "epoch",
            rtt_text_at(2, 0, "SS\n", 5),
            rtt_text_at(2, 0, "PASS\n", 10),
        ),
    ] {
        let first = rtt_text_at(1, 0, "PA", 2);
        let words = ["--until", "PASS", "--timeout", SHORT_LIMIT];
        let halves = vec![first.clone(), second.clone(), unanswered()];
        let output = bounded_run(halves, true, &words).await;
        assert_eq!(code(&output), Some(7), "{name}: {output:?}");
        assert_not_seen(&stdout(&output), "PASS");

        let whole = vec![first, second, third, unanswered()];
        let output = bounded_run(whole, true, &words).await;
        assert_eq!(code(&output), Some(0), "{name}: {output:?}");
        assert_eq!(end_of(&stdout(&output))["until"]["found"], true, "{name}");
    }
}

/// Exit and error name of a --json run that ended before the text
fn assert_ended_unseen(ended: &Ended, exit: i32, name: &str) {
    assert_eq!(ended.code, Some(exit), "{name}: {}", ended.stderr);
    let last = json_lines(&ended.stdout).pop().unwrap();
    assert_eq!(last["ok"], false, "{last}");
    assert_eq!(last["error"]["name"], name, "{last}");
    assert_not_seen(&ended.stdout, "PASS");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_closed_before_the_text_exits_9_and_says_it_was_not_seen() {
    let words = ["--until", "PASS", "--timeout", LONG_LIMIT];
    let closed = || vec![rtt_text("tick 0\n", 7), session_detached()];
    let output = bounded_run(closed(), false, &words).await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    assert_eq!(stdout(&output), "tick 0\n");
    let said = stderr(&output);
    let end = said.lines().find(|line| line.starts_with("rtt ended:"));
    let end = end.unwrap_or_else(|| panic!("no end line: {said}"));
    assert!(end.contains("session_closed"), "{end}");
    assert!(end.contains("PASS not seen"), "{end}");

    // Without --until the same end keeps exit 0
    let output = bounded_run(closed(), false, &words[2..]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");

    // A detach, then a clean hub stop, which closes its sessions first
    for stop in [false, true] {
        let (hub, url) = rtt_hub().await;
        let (owner, id) = owned(&url).await;
        let id_text = id.to_string();
        let args = ["--json", "--session", &id_text, "--from", "oldest"];
        let mut run = Run::start(&url, &[&args[..], &words].concat());
        run.until("\"tick 2\"");
        if stop {
            hub.shutdown().await;
        } else {
            owner.session(id).detach().await.unwrap();
        }
        let ended = run.ended_within(LINE_BOUND).await;
        assert_ended_unseen(&ended, 9, "session_closed");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stopped_before_the_text_exits_3_and_keeps_its_cause() {
    let (url, _) = stopping_rtt_hub().await;
    let args = [&OLDEST[..], &["--until", "PASS"]].concat();
    let ended = Run::start(&url, &args).ended_within(LINE_BOUND).await;
    assert_ended_unseen(&ended, 3, "hub_stopped");
    assert_eq!(end_of(&ended.stdout)["cause"], RTT_STOP_CAUSE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_error_before_the_text_keeps_its_own_exit() {
    let refused = state_refusal("rtt_not_subscribed", "fix_request");
    for (answer, exit) in [(refused, 5), (Value::Null, 3)] {
        let answers = vec![rtt_text("tick 0\n", 7), answer];
        let words = ["--until", "PASS", "--timeout", LONG_LIMIT];
        let output = bounded_run(answers, true, &words).await;
        assert_eq!(code(&output), Some(exit), "{output:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_before_the_text_keeps_exit_0_and_says_it_was_not_seen() {
    let url = scripted_hub(true, text_then(unanswered())).await;
    let args = [&OLDEST[..], &["--until", "PASS", "--timeout", LONG_LIMIT]].concat();
    let mut run = Run::start(&url, &args);
    run.until("tick 0");
    let ended = run.interrupt(SIGNAL_MARGIN).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(end_of(&ended.stdout)["ended"], "interrupted");
    assert_not_seen(&ended.stdout, "PASS");
    assert_eq!(end_of(&ended.stdout)["timed_out"], false);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_that_leaves_before_the_text_keeps_exit_0() {
    let answers = reads([rtt_text("", 0), unanswered()]);
    let (url, requests) = recording_hub(true, answers).await;
    let args = [
        "--hub",
        &url,
        "rtt",
        "--session",
        STUB_SESSION,
        "--from",
        "oldest",
        "--until",
        "PASS",
        "--timeout",
        LONG_LIMIT,
    ];
    let (mut child, _data) = common::spawn(&args);
    let stdout = child.stdout.take().unwrap();
    requested(&requests, "rtt.read", 2).await;
    drop(stdout);
    let exit = common::ended_within(&mut child, common::END_BOUND, "opi rtt").await;
    assert_eq!(exit, Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_match_next_names_the_first_byte_not_printed() {
    let text = "boot\nPASS 3\nafter\n";
    let answers = || vec![rtt_text(text, text.len() as u64), unanswered()];
    let words = ["--until", "PASS"];
    let output = bounded_run(answers(), true, &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(end_of(&stdout(&output))["next"], 12, "{output:?}");
    let output = bounded_run(answers(), false, &words).await;
    assert!(stderr(&output).contains("(next 12)"), "{output:?}");
}

/// Up channels of the scripted channel answers, the second has no name
fn up_channels() -> Value {
    json!([
        {"number": 0, "name": "log", "size": 1024, "mode": "skip"},
        {"number": 1, "size": 512, "mode": "block"},
    ])
}

/// Scripted `rtt.subscribe` answer of a channel, down channels if reported
fn channel_subscribed(channel: u32, down: Option<Value>) -> Value {
    let mut result = json!({"channel": channel, "channels": up_channels(), "epoch": 1});
    if let Some(down) = down {
        result["down_channels"] = down;
    }
    json!({ "result": result })
}

/// Scripted answers of channels 0 and 1, each with its own reads
fn two_channels(zero: Vec<Value>, one: Vec<Value>) -> Vec<(&'static str, u32, Value)> {
    let mut answers = Vec::new();
    for (channel, texts) in [(0, zero), (1, one)] {
        answers.push(("rtt.subscribe", channel, channel_subscribed(channel, None)));
        let left = json!({"result": {"channel": channel}});
        answers.push(("rtt.unsubscribe", channel, left));
        answers.extend(texts.into_iter().map(|text| ("rtt.read", channel, text)));
    }
    answers
}

/// Run on channels 0 and 1 of the stub session, from the oldest byte
const BOTH: [&str; 8] = [
    "--session",
    STUB_SESSION,
    "--from",
    "oldest",
    "--channel",
    "0",
    "--channel",
    "1",
];

fn sorted_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    lines
}

/// The `channel` of every request of method, in rising order
fn channels_of(requests: &Requests, method: &str) -> Vec<u64> {
    let mut channels: Vec<u64> = params_of(requests, method)
        .iter()
        .map(|params| params["channel"].as_u64().unwrap())
        .collect();
    channels.sort_unstable();
    channels
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_channels_print_both_texts_each_line_with_its_channel_and_name() {
    let answers = two_channels(
        vec![rtt_text("tick 0\ntick 1\n", 14), unanswered()],
        vec![rtt_text("data\n", 5), unanswered()],
    );
    let (url, requests) = channel_hub(answers).await;
    let mut run = Run::start(&url, &BOTH);
    run.until("tick 1\n");
    run.until("data\n");
    let ended = run.interrupt(SIGNAL_MARGIN).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let printed = ["[0 log] tick 0", "[0 log] tick 1", "[1] data"];
    assert_eq!(sorted_lines(&ended.stdout), printed);
    assert_eq!(channels_of(&requests, "rtt.subscribe"), [0, 1]);
    let connections = connections_of(&requests, "rtt.subscribe");
    assert_eq!(connections[0], connections[1], "one connection for both");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_channels_with_json_give_the_usual_lines_with_their_channel() {
    let answers = two_channels(
        vec![rtt_text("tick 0\n", 7), unanswered()],
        vec![rtt_text("data\n", 5), unanswered()],
    );
    let (url, _) = channel_hub(answers).await;
    let mut run = Run::start(&url, &[&["--json"], &BOTH[..]].concat());
    run.until("tick 0");
    run.until("data");
    let ended = run.interrupt(SIGNAL_MARGIN).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let mut lines = json_lines(&ended.stdout);
    let last = lines.pop().unwrap();
    assert_eq!(last["result"]["ended"], "interrupted", "{last}");
    lines.sort_by_key(|line| line["channel"].as_u64());
    let data = json!({"channel": 1, "offset": 0, "text": "data"});
    assert_eq!(lines, [text_line(0, "tick 0"), data]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_split_over_reads_is_not_mixed_with_the_other_channels_line() {
    let after = |ms: u64, text: Value| late(&[], Duration::from_millis(ms), &text);
    let answers = two_channels(
        vec![
            rtt_text("ab", 2),
            after(1200, rtt_text("cd\n", 5)),
            unanswered(),
        ],
        vec![after(400, rtt_text("XY\n", 3)), unanswered()],
    );
    let (url, _) = channel_hub(answers).await;
    let mut run = Run::start(&url, &BOTH);
    run.until("cd\n");
    let ended = run.interrupt(SIGNAL_MARGIN).await;
    assert_eq!(sorted_lines(&ended.stdout), ["[0 log] abcd", "[1] XY"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quiet_channel_does_not_hold_back_the_text_of_another() {
    for silent in [0, 1] {
        let talks = vec![rtt_text("one\n", 4), rtt_text("two\n", 8), unanswered()];
        let (zero, one) = match silent {
            0 => (vec![quiet()], talks),
            _ => (talks, vec![quiet()]),
        };
        let (url, requests) = channel_hub(two_channels(zero, one)).await;
        let mut run = Run::start(&url, &BOTH);
        run.until("two\n");
        let ended = run.interrupt(SIGNAL_MARGIN).await;
        assert_eq!(ended.code, Some(0), "silent {silent}: {}", ended.stderr);
        // The hub answers one call at a time, so this wait holds the other channel
        let reads = params_of(&requests, "rtt.read");
        let waits: Vec<_> = reads
            .iter()
            .filter(|read| read["channel"] == silent)
            .map(|read| read["wait_ms"].as_u64().unwrap())
            .collect();
        assert!(!waits.is_empty(), "{reads:?}");
        assert!(waits.iter().all(|wait| *wait < READ_WAIT_MS), "{reads:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_channel_flag_prints_bare_target_text_even_when_it_has_a_name() {
    for (flag, text) in [
        (&[][..], "tick 0\n"),
        (&["--channel", "0"], "tick 0\n"),
        (&["--channel", "1"], "data\n"),
    ] {
        let next = text.len() as u64;
        let reads = || vec![rtt_text(text, next), session_detached()];
        let (url, requests) = channel_hub(two_channels(reads(), reads())).await;
        let args = [&["rtt"], &BOTH[..4], flag].concat();
        let output = opi_at(&url, &args).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        assert_eq!(stdout(&output), text);
        let end = format!("rtt ended: session_closed (next {next})\n");
        assert_eq!(stderr(&output), end);
        assert_eq!(params_of(&requests, "rtt.subscribe").len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_channel_ends_the_run_before_any_text_as_it_does_alone() {
    let missing = || state_refusal("rtt_channel_missing", "fix_request");
    let answers = || {
        let mut answers = two_channels(vec![rtt_text("tick 0\n", 7), unanswered()], Vec::new());
        answers.retain(|(method, channel, _)| (*method, *channel) != ("rtt.subscribe", 1));
        answers.push(("rtt.subscribe", 1, missing()));
        answers
    };
    let (url, _) = channel_hub(answers()).await;
    let alone = opi_at(&url, &[&["rtt"], &BOTH[..4], &["--channel", "1"]].concat()).await;
    assert_eq!(code(&alone), Some(5), "{alone:?}");

    let (url, requests) = channel_hub(answers()).await;
    let both = opi_at(&url, &[&["rtt"], &BOTH[..]].concat()).await;
    assert_eq!(code(&both), Some(5), "{both:?}");
    assert_eq!(stdout(&both), "");
    let said = stderr(&both);
    assert!(said.contains("channel 1"), "{said}");
    for line in stderr(&alone).lines() {
        let line = line
            .trim_start_matches("opi: ")
            .trim_start_matches("error: ");
        assert!(said.contains(line), "{line}: {said}");
    }
    assert_eq!(channels_of(&requests, "rtt.unsubscribe"), [0]);
}

#[test]
fn input_with_several_channels_needs_a_down_channel() {
    let args = [
        "rtt",
        "--channel",
        "0",
        "--channel",
        "1",
        "--input",
        "--session",
        STUB_SESSION,
    ];
    let output = opi(&args, &CLOSED);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let said = stderr(&output);
    assert!(said.contains("--down-channel"), "{said}");

    // Named, the run goes on to the hub that is not there
    let output = opi(&[&args[..], &["--down-channel", "0"]].concat(), &CLOSED);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
}

/// Prefix of a channel's lines as the hub names it
async fn prefix_of(client: &Client, id: SessionId, channel: u32) -> String {
    let params = RttSubscribeParams {
        session_id: id,
        channel,
        control_block: None,
    };
    let subscribed = client.call::<RttSubscribe>(params).await.unwrap();
    let mut channels = subscribed.channels.into_iter();
    let up = channels.find(|up| up.number == channel).unwrap();
    match up.name {
        Some(name) => format!("[{channel} {name}] "),
        None => format!("[{channel}] "),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_beside_two_channels_goes_to_the_named_down_channel() {
    let (hub, url) = rtt_hub().await;
    let id = unowned_session(&url, TARGET, None, false).await;
    let observer = client(&url, "observer").await;
    let zero = prefix_of(&observer, id, 0).await;
    let one = prefix_of(&observer, id, 1).await;
    let id = id.to_string();
    let args = [
        "--session",
        &id,
        "--from",
        "oldest",
        "--channel",
        "0",
        "--channel",
        "1",
        "--input",
        "--down-channel",
        "0",
    ];
    let mut run = Run::with_stdin(&url, &args);
    run.until("tick 2\n");
    // The scripted target echoes down channel 0 on up channel 1
    run.write(b"ping\n");
    run.until("ping\n");
    let ended = run.interrupt(LINE_BOUND).await;
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let lines: Vec<&str> = ended.stdout.lines().collect();
    for text in ["tick 0", "tick 1", "tick 2"] {
        assert!(lines.contains(&&*format!("{zero}{text}")), "{lines:?}");
    }
    assert!(lines.contains(&&*format!("{one}ping")), "{lines:?}");
    observer.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_is_searched_in_every_channel_and_never_across_two() {
    let run = async |zero: Vec<Value>, one: Vec<Value>| {
        let (url, _) = channel_hub(two_channels(zero, one)).await;
        let bounds = ["--until", "PASS", "--timeout", SHORT_LIMIT];
        opi_at(&url, &[&["rtt"], &BOTH[..], &bounds].concat()).await
    };
    let quiet = || vec![rtt_text("tick 0\n", 7), unanswered()];
    let pass = || vec![rtt_text("PASS 3\nafter\n", 13), unanswered()];
    for (zero, one, line) in [
        (pass(), quiet(), "[0 log] PASS 3"),
        (quiet(), pass(), "[1] PASS 3"),
    ] {
        let output = run(zero, one).await;
        assert_eq!(code(&output), Some(0), "{line}: {output:?}");
        let text = stdout(&output);
        assert!(text.lines().any(|printed| printed == line), "{text}");
        assert!(!text.contains("after"), "{text}");
    }

    let halves = |text: &str| vec![rtt_text(text, text.len() as u64), unanswered()];
    let output = run(halves("PA"), halves("SS\n")).await;
    assert_eq!(code(&output), Some(7), "{output:?}");
    let output = run(halves("SS\n"), halves("PA")).await;
    assert_eq!(code(&output), Some(7), "{output:?}");
}

/// Listing run on the stub session, and the requests it sent
async fn list_run(answer: Value, words: &[&str]) -> (Output, Requests) {
    let mut answers = Vec::new();
    for channel in [0, 1] {
        answers.push(("rtt.subscribe", channel, answer.clone()));
        let left = json!({"result": {"channel": channel}});
        answers.push(("rtt.unsubscribe", channel, left));
    }
    let (url, requests) = channel_hub(answers).await;
    let args = [&["rtt", "--session", STUB_SESSION], words].concat();
    (opi_at(&url, &args).await, requests)
}

/// Printed lines without their indent
fn trimmed(text: &str) -> Vec<&str> {
    text.lines().map(str::trim).collect()
}

fn down_channels() -> Value {
    json!([{"number": 0, "name": "in", "size": 16}])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_prints_both_channel_lists_reads_nothing_unsubscribes_and_exits_0() {
    let answer = channel_subscribed(0, Some(down_channels()));
    let (output, requests) = list_run(answer, &["--list"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    let lines = trimmed(&text);
    assert_eq!(lines[0], "Up channels:", "{text}");
    assert_eq!(lines[1], "0: log (buffer size 1024, mode skip)", "{text}");
    assert!(lines[2].starts_with("1:"), "{text}");
    assert!(
        lines[2].ends_with("(buffer size 512, mode block)"),
        "{text}"
    );
    assert_eq!(lines[3], "Down channels:", "{text}");
    assert_eq!(lines[4], "0: in (buffer size 16)", "{text}");
    assert_eq!(lines.len(), 5, "{text}");
    assert_eq!(channels_of(&requests, "rtt.subscribe"), [0]);
    assert_eq!(channels_of(&requests, "rtt.unsubscribe"), [0]);
    assert!(params_of(&requests, "rtt.read").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_subscribes_the_first_channel_given() {
    let answer = channel_subscribed(1, Some(down_channels()));
    let (output, requests) =
        list_run(answer, &["--list", "--channel", "1", "--channel", "0"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(channels_of(&requests, "rtt.subscribe"), [1]);
    assert_eq!(channels_of(&requests, "rtt.unsubscribe"), [1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_says_none_for_an_empty_list_and_not_reported_for_an_older_hub() {
    let empty = json!({"result": {"channel": 0, "channels": [], "epoch": 1,
        "down_channels": []}});
    let (output, _) = list_run(empty, &["--list"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    let lines = trimmed(&text);
    assert_eq!(lines, ["Up channels:", "None.", "Down channels:", "None."]);

    let (output, _) = list_run(channel_subscribed(0, None), &["--list"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(
        text.contains("0: log (buffer size 1024, mode skip)"),
        "{text}"
    );
    let (_, down) = text.split_once("Down channels:").unwrap();
    assert!(down.contains("not reported by this opi-hub"), "{text}");
    assert!(!down.contains("None"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_with_json_is_one_document_with_both_lists() {
    let words = ["--list", "--json"];
    let answer = channel_subscribed(0, Some(down_channels()));
    let (output, _) = list_run(answer, &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let lines = json_lines(&stdout(&output));
    assert_eq!(lines.len(), 1, "{output:?}");
    assert_eq!(lines[0]["ok"], true, "{output:?}");
    assert_eq!(lines[0]["result"]["channels"], up_channels());
    assert_eq!(lines[0]["result"]["down_channels"], down_channels());

    // An older hub's list is not known, so it is not an empty one
    let (output, _) = list_run(channel_subscribed(0, None), &words).await;
    let result = &json_lines(&stdout(&output))[0]["result"];
    assert_eq!(result["channels"], up_channels(), "{result}");
    assert!(result["down_channels"].is_null(), "{result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_refused_by_the_hub_ends_as_the_reading_run_does() {
    let hint = "pass --channel with a channel the firmware has";
    for (reason, hinted) in [
        ("rtt_control_block_not_found", false),
        ("rtt_channel_missing", true),
    ] {
        let refusal = || state_refusal(reason, "fix_request");
        let (reading, _) = list_run(refusal(), &[]).await;
        let (listing, _) = list_run(refusal(), &["--list"]).await;
        assert_eq!(code(&reading), Some(5), "{reason}: {reading:?}");
        assert_eq!(code(&listing), code(&reading), "{reason}: {listing:?}");
        assert_eq!(stdout(&listing), "", "{reason}");
        let said = stderr(&listing);
        assert!(said.contains("invalid state"), "{reason}: {said}");
        assert_eq!(said.contains(hint), hinted, "{reason}: {said}");
        if !hinted {
            assert_eq!(said, stderr(&reading), "{reason}");
        }
    }
}

#[test]
fn list_conflicts_with_every_option_of_a_reading_run() {
    for other in [
        &["--input"][..],
        &["--from", "oldest"],
        &["--until", "PASS"],
        &["--timeout", SHORT_LIMIT],
    ] {
        let output = opi(&[&["rtt", "--list"], other].concat(), &CLOSED);
        assert_eq!(output.status.code(), Some(2), "{other:?}: {output:?}");
        let said = stderr(&output);
        assert!(said.contains("cannot be used with"), "{other:?}: {said}");
        assert!(said.contains("--list") && said.contains(other[0]), "{said}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_shows_the_channels_of_a_real_hub_and_leaves_the_session_open() {
    let (hub, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let output = opi_at(&url, &["rtt", "--list", "--session", &id.to_string()]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(trimmed(&text)[1].starts_with("0: "), "{text}");
    assert!(trimmed(&text)[2].starts_with("1: "), "{text}");
    // The list left no subscriber, so this one attaches RTT again
    assert_eq!(subscribe(&owner, id).await.unwrap(), 2);
    owner.close().await;
    hub.shutdown().await;
}
