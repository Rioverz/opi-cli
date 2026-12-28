//! Feed lines of session watch and log show with in-process opi-hub

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

use common::hub::{
    FLASH, TARGET, TEST_HUB_QUEUE_CAPACITY, catalog, client, code, image, scripted_worker, serve,
    stderr, stdout, unowned_session, url_of, worker_config,
};
use common::stall::{BOUND, PIPE_BYTES, STALL, Stalled, stall_hub};
use common::{LINE_BOUND, Running, document, golden, opi, temp_dir};
use opi_cli::out::QUEUE_BATCHES;
use opi_client::Client;
use opi_hub::{HubLog, HubServerTask, RpcState};
use opi_protocol::{DISCOVERY_FILE, OVERFLOW_LAG, SESSION_FILE_FORMAT, SessionId, TargetTransport};
use serde_json::Value;

/// F072 main flash base as a number
const FLASH_BASE: u64 = 0x0800_0000;
/// Session status poll interval
const STATUS_POLL: Duration = Duration::from_millis(20);

/// opi-hub that saves session events as a started hub does
/// Unattended takeover allowed, so a force with --yes goes through
async fn saving_hub(scenario: &str, logs: &Path) -> HubServerTask {
    let log: &'static HubLog = Box::leak(Box::new(HubLog::open(logs).unwrap()));
    serve(
        RpcState::with_supervisor(worker_config(scripted_worker(), &[scenario]), catalog())
            .with_directories(logs.join(DISCOVERY_FILE), logs.to_path_buf())
            .with_hub_log(log)
            .with_unattended_takeover(true),
    )
    .await
}

/// Run opi-cli named cli against opi-hub url
async fn cli(url: &str, words: &[&str]) -> std::process::Output {
    let mut all = vec!["--client-id", "cli"];
    all.extend(words);
    common::hub::opi_at(url, &all).await
}

/// Snapshot event sequence from watch start line
fn snapshot_seq(start: &str) -> u64 {
    start
        .strip_prefix("watching 1 session(s) from event ")
        .and_then(|rest| rest.split(';').next())
        .and_then(|seq| seq.parse().ok())
        .unwrap_or_else(|| panic!("not the start line: {start:?}"))
}

/// Mask per-run feed words, operation ids, times, durations
fn masked(line: &str) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    let mut out = Vec::new();
    for (at, word) in words.iter().enumerate() {
        let next = words.get(at + 1).copied().unwrap_or("");
        let before = if at == 0 { "" } else { words[at - 1] };
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        let masked = if word.len() > 1 && word.starts_with('#') && digits(&word[1..]) {
            "#n".to_owned()
        } else if word.len() == 12 && word.as_bytes()[2] == b':' && word.as_bytes()[8] == b'.' {
            "<time>".to_owned()
        } else if word.len() > 5 && word.starts_with("conn-") && digits(&word[5..]) {
            "conn-<n>".to_owned()
        } else if before == "since" {
            "<since>".to_owned()
        } else if word.parse::<f64>().is_ok()
            && (next.starts_with("ms") || next == "s" || next.starts_with("s,"))
        {
            "<d>".to_owned()
        } else {
            (*word).to_owned()
        };
        out.push(masked);
    }
    out.join(" ")
}

/// Count hex pairs after the reply time in ms, or in the whole line without one
fn hex_pairs(line: &str) -> usize {
    line.split_once(" ms")
        .map_or(line, |(_, after)| after)
        .split(' ')
        .filter(|word| word.len() == 2 && word.bytes().all(|b| b.is_ascii_hexdigit()))
        .count()
}

/// Strip read result lines, time masked and bytes dropped
fn read_results_bare(lines: &[String]) -> Vec<String> {
    let reads: Vec<&str> = lines
        .iter()
        .filter(|line| line.contains(" debug_read_memory "))
        .filter_map(|line| line.split(' ').next())
        .collect();
    lines
        .iter()
        .map(|line| {
            let mut words = line.splitn(3, ' ');
            let (id, _, rest) = (words.next(), words.next(), words.next().unwrap_or(""));
            match id {
                Some(id) if reads.contains(&id) && rest.starts_with("hub ok") => {
                    format!("{id} <time> {}", rest.split(", ").next().unwrap_or(rest))
                }
                _ => line.clone(),
            }
        })
        .collect()
}

/// Check watch event lines for flash, reads, refusal, force
fn assert_done_means(events: &[String]) {
    // Flash lines share one operation id
    let issued = events
        .iter()
        .find(|line| line.contains(" cli flash_program 4 B @0x08000000 (raw)"))
        .unwrap_or_else(|| panic!("no flash issued line: {events:?}"));
    let op = issued.split(' ').next().unwrap();
    let flash: Vec<&String> = events
        .iter()
        .filter(|line| line.starts_with(&format!("{op} ")))
        .collect();
    assert!(
        flash.iter().any(|line| line.contains(" hub program ")),
        "{flash:?}"
    );
    assert!(
        flash
            .last()
            .is_some_and(|line| line.contains(" hub ok ") && line.ends_with(" bytes written")),
        "{flash:?}"
    );
    // Bytes shown up to 16 bytes, 17 bytes shows length only
    let reads: Vec<&String> = events
        .iter()
        .filter(|line| line.contains(" hub ok ") && !line.starts_with(&format!("{op} ")))
        .collect();
    assert_eq!(hex_pairs(reads[0]), 16, "{reads:?}");
    assert_eq!(hex_pairs(reads[1]), 0, "{reads:?}");
    assert!(
        events
            .iter()
            .any(|line| line.contains(" debug_read_memory 17 B @0x20000000")),
        "{events:?}"
    );
    // Refusal names holder, force gives reason
    assert!(
        events.iter().any(|line| line.starts_with("-- ")
            && line.contains(
                " cli debug_halt refused no_controller: held by holder (explicit) since "
            )),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|line| line.ends_with(" key holder -> cli (force: \"bench reset\")")),
        "{events:?}"
    );
}

/// Log show lines of saved file after sequence
///
/// Segment header has no sequence and is cut
async fn log_show_after(sessions: &Path, seq: u64, cut_file: &Path) -> Vec<String> {
    let files: Vec<_> = std::fs::read_dir(sessions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let saved = std::fs::read_to_string(&files[0]).unwrap();
    let cut: String = saved
        .lines()
        .filter(|line| {
            let value: Value = serde_json::from_str(line).unwrap();
            value["params"]["event_seq"]
                .as_u64()
                .is_some_and(|line_seq| line_seq > seq)
        })
        .fold(String::new(), |mut cut, line| {
            cut.push_str(line);
            cut.push('\n');
            cut
        });
    std::fs::write(cut_file, cut).unwrap();
    let path = cut_file.to_str().unwrap().to_owned();
    let output = tokio::task::spawn_blocking(move || opi(&["log", "show", &path], &[]))
        .await
        .unwrap();
    assert_eq!(code(&output), Some(0), "{output:?}");
    stdout(&output).lines().map(str::to_owned).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_prints_feed_lines_and_log_show_prints_the_same_from_the_saved_file() {
    let dir = temp_dir();
    let logs = dir.path().join("logs");
    let hub = saving_hub("success", &logs).await;
    let url = url_of(&hub);
    // Attach over JTAG, unqualified target, flash policy allows program
    let id = unowned_session(&url, TARGET, Some(TargetTransport::Jtag), true).await;
    let session = id.to_string();
    let mut watch = Running::start(&url, &["session", "watch", "--session", &session]);
    let seq = snapshot_seq(&watch.line());
    let listed = watch.line();
    assert!(listed.contains(&session), "{listed}");

    let image = image(dir.path());
    let image = image.to_str().unwrap();
    for words in [
        &[
            "flash",
            "program",
            image,
            "--base-address",
            FLASH,
            "--session",
            &session,
        ][..],
        &["mem", "read", "0x20000000", "16", "--session", &session][..],
        &["mem", "read", "0x20000000", "17", "--session", &session][..],
    ] {
        let output = cli(&url, words).await;
        assert_eq!(code(&output), Some(0), "{words:?}: {output:?}");
    }
    // Holder takes key, other write refused, force releases it
    let holder = client(&url, "holder").await;
    holder.session(id).acquire_control().await.unwrap();
    let other = client(&url, "cli").await;
    other.session(id).halt(None).await.unwrap_err();
    other.close().await;
    let output = cli(
        &url,
        &[
            "control",
            "force",
            "--reason",
            "bench reset",
            "--yes",
            "--session",
            &session,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    // Detach, scripted release unknown, exit 9, session closes
    let output = cli(&url, &["session", "detach", "--session", &session]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");

    // Watch ends on session close, event lines then end line
    let (exit, lines) = watch.rest().await;
    assert_eq!(exit, Some(0), "{lines:?}");
    let (events, end) = lines.split_at(lines.len() - 1);
    assert!(
        end[0].starts_with("watch ended: session_closed"),
        "{lines:?}"
    );
    let text: String = events.iter().map(|line| masked(line) + "\n").collect();
    golden("tests/golden/feed-watch.txt", &text);

    assert_done_means(events);

    // opi-hub writes the saved file on its own thread, its stop writes the rest
    holder.close().await;
    hub.shutdown().await;

    // Saved file prints same lines, read results lack time and bytes
    let shown = log_show_after(&logs.join("sessions"), seq, &dir.path().join("cut.jsonl")).await;
    assert_eq!(
        read_results_bare(&shown),
        read_results_bare(events),
        "log show differs from watch"
    );
}

/// GDB packet with checksum
fn packet(body: &str) -> Vec<u8> {
    let sum = body.bytes().fold(0u8, u8::wrapping_add);
    format!("${body}#{sum:02x}").into_bytes()
}

/// Send GDB packet and read answer body
fn exchange(stream: &mut TcpStream, body: &str) -> String {
    stream.write_all(&packet(body)).unwrap();
    let mut answer = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + LINE_BOUND;
    loop {
        if let Some(start) = answer.iter().position(|byte| *byte == b'$')
            && let Some(hash) = answer[start..].iter().position(|byte| *byte == b'#')
            && answer.len() >= start + hash + 3
        {
            stream.write_all(b"+").unwrap();
            return String::from_utf8_lossy(&answer[start + 1..start + hash]).into_owned();
        }
        assert!(Instant::now() < deadline, "no answer to {body}");
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => panic!("the door closed: {answer:?}"),
            Ok(read) => answer.extend_from_slice(&chunk[..read]),
        }
    }
}

/// Wait, bounded, until the session has no controller
async fn until_no_controller(url: &str, id: SessionId) {
    let observer = client(url, "observer").await;
    let started = Instant::now();
    loop {
        let controller = observer.session(id).status().await.unwrap().controller;
        if controller.is_none() {
            break;
        }
        assert!(
            started.elapsed() < LINE_BOUND,
            "controller still held after {LINE_BOUND:?}: {controller:?}"
        );
        tokio::time::sleep(STATUS_POLL).await;
    }
    observer.close().await;
}

/// Read count of a fold line, none for other lines
fn fold_reads(line: &str) -> Option<usize> {
    if !line.contains(" gdb read ") {
        return None;
    }
    line.rsplit('(')
        .next()
        .and_then(|rest| rest.strip_suffix(" reads)"))
        .and_then(|count| count.parse().ok())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gdb_read_in_blocks_is_one_fold_in_the_saved_log_and_every_read_on_the_watch() {
    let dir = temp_dir();
    let logs = dir.path().join("logs");
    let hub = saving_hub("small-memory-blocks", &logs).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;
    let session = id.to_string();
    let mut text = Running::start(&url, &["session", "watch", "--session", &session]);
    let mut json = Running::start(&url, &["--json", "session", "watch", "--session", &session]);
    let seq = snapshot_seq(&text.line());
    text.line();
    json.line();

    // Read 4 KiB over GDB in blocks, sizes and count vary
    let observer = client(&url, "observer").await;
    let door = observer
        .session(id)
        .status()
        .await
        .unwrap()
        .gdb_address
        .unwrap();
    observer.close().await;
    tokio::task::spawn_blocking(move || {
        let mut gdb = TcpStream::connect(&door).unwrap();
        gdb.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        exchange(&mut gdb, "qSupported:multiprocess+;swbreak+");
        let bytes = exchange(&mut gdb, "m20000000,1000");
        assert_eq!(bytes.len(), 2 * 4096, "{bytes}");
    })
    .await
    .unwrap();
    // GDB socket closed, wait until the hub drops its key
    until_no_controller(&url, id).await;
    // Detach, scripted release unknown, exit 9, session closes
    let output = cli(&url, &["session", "detach", "--session", &session]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");

    // Read count from --json, one issued and one result per read
    let (exit, rest) = json.rest().await;
    assert_eq!(exit, Some(0), "{rest:?}");
    let reads: Vec<Value> = rest
        .iter()
        .filter(|line| line.contains("\"debug.read_memory\""))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let blocks = reads
        .iter()
        .filter(|read| read["params"]["phase"] == "issued")
        .count();
    assert_eq!(
        reads.len(),
        2 * blocks,
        "--json keeps each issued and result"
    );
    assert!(blocks >= 16, "{reads:?}");

    // Watch may split the fold on wall-clock quiet, each read still shows
    let (exit, lines) = text.rest().await;
    assert_eq!(exit, Some(0), "{lines:?}");
    let in_folds: Vec<usize> = lines.iter().filter_map(|line| fold_reads(line)).collect();
    let alone = lines
        .iter()
        .filter(|line| line.contains(" debug_read_memory "))
        .count();
    assert!(!in_folds.is_empty(), "no fold line: {lines:?}");
    assert_eq!(in_folds.iter().sum::<usize>() + alone, blocks, "{lines:?}");

    // opi-hub writes the saved file on its own thread, its stop writes the rest
    hub.shutdown().await;

    // Saved log folds by opi-hub clock, one issued and one result line
    let shown = log_show_after(&logs.join("sessions"), seq, &dir.path().join("cut.jsonl")).await;
    let folded: Vec<usize> = shown
        .iter()
        .enumerate()
        .filter(|(_, line)| fold_reads(line).is_some())
        .map(|(at, _)| at)
        .collect();
    assert_eq!(folded.len(), 1, "one issued line: {shown:?}");
    assert!(shown[folded[0] + 1].contains(" hub ok "), "{shown:?}");
    assert!(
        !shown
            .iter()
            .any(|line| line.contains(" debug_read_memory ")),
        "no block shows alone: {shown:?}"
    );
    assert_eq!(fold_reads(&shown[folded[0]]), Some(blocks), "{shown:?}");
}

/// Session of the saved lines
const SAVED_SESSION: &str = "sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e";
/// Start of an opi-cli stderr warning
const WARNING: &str = "opi: warning: ";

/// Saved event line in opi-hub format
fn saved_line(seq: u64, phase: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"method\":\"session.operation\",\"params\":{{\"event_seq\":{seq},\
         \"time_ms\":1710000001000,\"session_id\":\"{SAVED_SESSION}\",\
         \"operation\":{{\"kind\":\"debug.halt\",\"operation_id\":11}},\"phase\":\"{phase}\",\
         \"origin\":{{\"client_id\":\"cli\",\"connection_id\":7,\"kind\":\"rpc\"}}}}}}"
    )
}

#[test]
fn log_show_needs_no_hub_shows_a_line_it_cannot_read_and_names_a_missing_file() {
    let dir = temp_dir();
    let file = dir.path().join("sess.jsonl");
    std::fs::write(
        &file,
        format!(
            "{}\nnot a notification\n{}\n",
            saved_line(1, "issued"),
            saved_line(2, "cancelled")
        ),
    )
    .unwrap();
    let path = file.to_str().unwrap();

    // No hub in sandbox, log show never asks one
    let output = opi(&["log", "show", path], &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "#11 16:00:01.000 cli debug_halt\n?? not a notification\n#11 16:00:01.000 hub cancelled\n"
    );

    let output = opi(&["--json", "log", "show", path], &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let lines: Vec<Value> = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(lines[0]["method"], "session.operation", "{lines:?}");
    assert_eq!(lines[0]["params"]["phase"], "issued", "{lines:?}");
    assert_eq!(lines[1]["unreadable"], "not a notification", "{lines:?}");
    assert_eq!(lines[2]["params"]["phase"], "cancelled", "{lines:?}");
    assert_eq!(lines[3]["result"]["events"], 2, "{lines:?}");
    assert_eq!(lines[3]["result"]["unreadable"], 1, "{lines:?}");

    let missing = dir.path().join("gone.jsonl");
    let missing = missing.to_str().unwrap();
    let output = opi(&["log", "show", missing], &[]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(stderr(&output).contains(missing), "{output:?}");
    let output = opi(&["--json", "log", "show", missing], &[]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(
        document(&output)["error"]["name"],
        "unreadable_file",
        "{output:?}"
    );
}

/// Segment header, no `first_event_seq`, `format` as given or absent
fn segment_line(format: Option<Value>) -> String {
    let mut params = serde_json::json!({"session_id": SAVED_SESSION, "values": false});
    if let Some(format) = format {
        params["format"] = format;
    }
    serde_json::json!({"jsonrpc": "2.0", "method": "log.segment", "params": params}).to_string()
}

/// Session file of two segment headers of `format`, one event between
fn two_segments(format: u64) -> String {
    let header = segment_line(Some(format.into()));
    format!("{header}\n{}\n{header}\n", saved_line(1, "issued"))
}

/// Temp folder and a session file path in it
fn session_file() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = temp_dir();
    let file = dir.path().join("sess.jsonl");
    (dir, file)
}

/// Parsed JSON lines, segment header format member removed
fn without_format(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .map(|line| {
            let mut value: Value = serde_json::from_str(line).unwrap();
            if value["method"] == "log.segment" {
                value["params"].as_object_mut().unwrap().remove("format");
            }
            value
        })
        .collect()
}

#[test]
fn log_show_warns_once_on_a_newer_format_and_prints_as_for_the_known_one() {
    let (_dir, file) = session_file();
    let path = file.to_str().unwrap();
    let newer = u64::from(SESSION_FILE_FORMAT) + 1;
    let warning = format!(
        "{WARNING}{path}: session file format {newer}; this opi-cli reads format \
         {SESSION_FILE_FORMAT} and may misread it"
    );
    // Same path for both formats, the --json result names it
    let show = |format: u64, json: bool| {
        std::fs::write(&file, two_segments(format)).unwrap();
        let args: &[&str] = if json {
            &["--json", "log", "show", path]
        } else {
            &["log", "show", path]
        };
        opi(args, &[])
    };
    for json in [false, true] {
        let known = show(SESSION_FILE_FORMAT.into(), json);
        let read = show(newer, json);
        assert_eq!(code(&known), Some(0), "{known:?}");
        assert_eq!(code(&read), Some(0), "{read:?}");
        assert!(!stderr(&known).contains(WARNING), "{known:?}");
        let text = stderr(&read);
        assert_eq!(text.matches(WARNING).count(), 1, "{text}");
        assert!(text.contains(&warning), "{text}");
        if json {
            assert_eq!(
                without_format(&stdout(&read)),
                without_format(&stdout(&known))
            );
        } else {
            assert_eq!(read.stdout, known.stdout, "{read:?}");
        }
    }
}

#[test]
fn log_show_warns_only_for_a_header_format_above_the_known_one() {
    let (_dir, file) = session_file();
    let path = file.to_str().unwrap();
    let newer = u64::from(SESSION_FILE_FORMAT) + 1;
    let mut operation: Value = serde_json::from_str(&saved_line(1, "issued")).unwrap();
    operation["params"]["format"] = newer.into();
    let quiet = [
        segment_line(Some(SESSION_FILE_FORMAT.into())),
        segment_line(None),
        segment_line(Some(newer.to_string().into())),
        segment_line(Some((-1).into())),
        operation.to_string(),
    ];
    for line in quiet {
        std::fs::write(&file, format!("{line}\n")).unwrap();
        let output = opi(&["log", "show", path], &[]);
        assert_eq!(code(&output), Some(0), "{line}: {output:?}");
        assert!(!stderr(&output).contains(WARNING), "{line}: {output:?}");
    }
    let above_u32 = u64::from(u32::MAX) + 1;
    std::fs::write(&file, format!("{}\n", segment_line(Some(above_u32.into())))).unwrap();
    let output = opi(&["log", "show", path], &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(
        stderr(&output).contains(&format!("session file format {above_u32};")),
        "{output:?}"
    );
}

#[test]
fn log_show_and_sym_find_name_a_missing_file_with_one_message() {
    let dir = temp_dir();
    let missing = dir.path().join("gone.jsonl");
    let missing = missing.to_str().unwrap();
    let log = opi(&["--json", "log", "show", missing], &[]);
    let sym = opi(&["--json", "sym", "find", missing, "f"], &[]);
    let (log, sym) = (
        document(&log)["error"].clone(),
        document(&sym)["error"].clone(),
    );
    assert_eq!(log["name"], "unreadable_file", "{log}");
    assert_eq!(sym["name"], "unreadable_file", "{sym}");
    let message = log["message"].as_str();
    assert!(message.is_some_and(|text| text.contains(missing)), "{log}");
    assert_eq!(log["message"], sym["message"]);
}

#[test]
fn log_show_prints_a_line_that_is_not_utf8_as_unreadable_and_goes_on() {
    let dir = temp_dir();
    let file = dir.path().join("sess.jsonl");
    let mut bytes = format!("{}\n", saved_line(1, "issued")).into_bytes();
    bytes.extend_from_slice(b"{\"label\":\"\xff\"}\n");
    bytes.extend_from_slice(format!("{}\n", saved_line(2, "cancelled")).as_bytes());
    std::fs::write(&file, bytes).unwrap();
    let path = file.to_str().unwrap();

    let output = opi(&["log", "show", path], &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "#11 16:00:01.000 cli debug_halt\n?? {\"label\":\"\u{fffd}\"}\n#11 16:00:01.000 hub cancelled\n"
    );

    let output = opi(&["--json", "log", "show", path], &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let last: Value = serde_json::from_str(stdout(&output).lines().last().unwrap()).unwrap();
    assert_eq!(last["result"]["events"], 2, "{last:?}");
    assert_eq!(last["result"]["unreadable"], 1, "{last:?}");
}

#[test]
fn log_show_prints_the_lines_only_a_saved_file_has() {
    // Header, gap, reads, repeat fold and GDB block fold
    let output = opi(
        &["log", "show", "tests/fixtures/log-show-saved-lines.jsonl"],
        &[],
    );
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "-- log segment: first event 1, values on, target STM32F401RETx, probe 0483:374b:000001\n\
         -- 16:00:01.100 hub log gap: 3 events lost (2-4)\n\
         #12 16:00:01.200 cli debug_read_memory 4 B @0x20000000\n\
         #12 16:00:01.202 hub ok 2 ms, de ad be ef\n\
         #13 16:00:01.300 cli debug_read_memory 16 B @0x20000010\n\
         #13 16:00:01.301 hub ok 1 ms\n\
         -- 16:00:01.400 hub read 4 B @0x20000000 x5, same value (9-13, last 16:00:01.900)\n\
         #20 16:00:02.000 gdb read 192 B @0x08000000 (3 reads)\n\
         #20 16:00:02.011 hub ok 3 ms\n"
    );
}

#[test]
fn log_show_prints_an_rtt_line_as_a_feed_line_between_events() {
    // RTT line as the hub writes it: no event sequence, no time
    let rtt = "{\"jsonrpc\":\"2.0\",\"method\":\"log.rtt\",\"params\":{\"session_id\":\
               \"sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e\",\"subscribed\":{\"connection\":7,\"channel\":0}}}";
    let dir = temp_dir();
    let file = dir.path().join("sess.jsonl");
    let text = format!(
        "{}\n{rtt}\n{}\n",
        saved_line(1, "issued"),
        saved_line(2, "cancelled")
    );
    std::fs::write(&file, text).unwrap();
    let path = file.to_str().unwrap();

    let output = opi(&["log", "show", path], &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "#11 16:00:01.000 cli debug_halt\n\
         -- --:--:--.--- hub log.rtt {\"session_id\":\"sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e\",\
         \"subscribed\":{\"channel\":0,\"connection\":7}}\n\
         #11 16:00:01.000 hub cancelled\n"
    );

    let output = opi(&["--json", "log", "show", path], &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let lines: Vec<Value> = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(
        lines[1].to_string(),
        "{\"method\":\"log.rtt\",\"params\":{\"session_id\":\
         \"sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e\",\"subscribed\":{\"channel\":0,\"connection\":7}}}"
    );
    assert_eq!(lines[3]["result"]["events"], 3, "{lines:?}");
    assert_eq!(lines[3]["result"]["unreadable"], 0, "{lines:?}");
}

#[test]
fn a_segment_header_with_values_off_and_no_target_or_probe_says_so() {
    // Header written before opi-hub knows session, values off, no target
    let output = opi(
        &["log", "show", "tests/fixtures/log-show-segment-off.jsonl"],
        &[],
    );
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "-- log segment: first event 40, values off, target none, probe none\n"
    );
}

/// Read rounds before the stall, to measure an event line
const WARM_UP_ROUNDS: usize = 4;
/// Read rounds between two looks at the hub event sequence
const ROUNDS_PER_LOOK: usize = 64;

/// Watch stall test with opi-hub, controlling client and watch child
struct WatchStall {
    hub: HubServerTask,
    owner: Client,
    id: SessionId,
    watch: Stalled,
}

impl WatchStall {
    async fn start() -> Self {
        let hub = stall_hub(worker_config(scripted_worker(), &["success"]), None).await;
        let url = url_of(&hub);
        let owner = client(&url, "gdb-user").await;
        let (session, _) = owner
            .attach("scripted-probe", Some(TARGET), None, true, None)
            .await
            .unwrap();
        let id = session.id();
        let id_text = id.to_string();
        let args = [
            "--json",
            "--hub",
            &url,
            "session",
            "watch",
            "--session",
            &id_text,
        ];
        let mut watch = Stalled::start(&args, false, true);
        watch.until("its snapshot", |out| out.contains(&b'\n'));
        Self {
            hub,
            owner,
            id,
            watch,
        }
    }

    /// opi-hub event sequence now, from a fresh subscribe
    async fn event_seq(&self) -> u64 {
        let (snapshot, _events) = self.owner.subscribe().await.unwrap();
        snapshot.event_seq
    }

    /// Memory reads of the controlling client at once, events follow
    async fn round(&mut self) {
        let session = self.owner.session(self.id);
        let reads = (0..TEST_HUB_QUEUE_CAPACITY).map(|_| session.read_memory(FLASH_BASE, 4, None));
        for read in futures_util::future::join_all(reads).await {
            read.unwrap();
        }
    }

    /// Read rounds until the hub has stored count events past from
    async fn events_past(&mut self, from: u64, count: u64) -> u64 {
        loop {
            let seq = self.event_seq().await;
            if seq - from >= count {
                return seq;
            }
            for _ in 0..ROUNDS_PER_LOOK {
                self.round().await;
            }
        }
    }
}

/// Loss line and snapshot after first overflow line, lost count
///
/// Expected numbers from printed events and opi-hub snapshot
fn assert_loss_then_snapshot(events: &[Value], stdout: &str, id: &str) -> u64 {
    let at = events
        .iter()
        .position(|line| {
            line["method"] == "session.subscription_overflowed"
                || line["method"] == "opi-cli.events_dropped"
        })
        .unwrap_or_else(|| panic!("no overflow line: {stdout}"));
    // One session watched, so the last printed event is the last received
    let received = events[..at]
        .iter()
        .rev()
        .find_map(|line| line["params"]["event_seq"].as_u64())
        .unwrap();
    let line = &events[at + 1];
    assert_eq!(line["method"], "opi-cli.resubscribed", "{line}");
    let snapshot = &events[at + 2]["snapshot"];
    let snapshot_seq = snapshot["event_seq"]
        .as_u64()
        .unwrap_or_else(|| panic!("{line}"));
    let lost = line["params"]["lost"].as_u64().unwrap();
    assert!(lost > 0, "{line}");
    assert_eq!(lost, snapshot_seq - received, "{line} {snapshot}");
    assert_eq!(
        line["params"]["first_lost_event_seq"],
        received + 1,
        "{line}"
    );
    assert_eq!(
        line["params"]["last_lost_event_seq"], snapshot_seq,
        "{line}"
    );
    assert!(
        snapshot["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["status"]["session_id"] == id),
        "{snapshot}"
    );
    for line in &events[at + 3..] {
        assert!(
            line["params"]["event_seq"]
                .as_u64()
                .is_some_and(|seq| seq > snapshot_seq),
            "{line}"
        );
    }
    lost
}

/// Event lines of watch stdout, skipping the snapshot line
fn event_lines(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("not JSON: {line}")))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_watch_prints_every_event_in_order_once_read_again() {
    let mut test = WatchStall::start().await;
    let before = test.event_seq().await;
    test.watch.stall();
    let stalled = Instant::now();
    // Fewer than the client queue holds, so nothing may overflow
    let fewer = OVERFLOW_LAG / 2;
    let last = test.events_past(before, fewer).await;
    tokio::time::sleep(STALL.saturating_sub(stalled.elapsed())).await;
    assert!(
        test.watch.running(),
        "watch ended during the stall: {}",
        test.watch.stderr()
    );
    let stall = stalled.elapsed();
    test.watch.resume();
    test.watch
        .until_line("the last event of the stall", |line| {
            serde_json::from_str::<Value>(line)
                .is_ok_and(|event| event["params"]["event_seq"].as_u64() == Some(last))
        });
    test.watch.interrupt();
    let ended = test.watch.ended(BOUND);
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let stdout = ended.stdout();
    let mut events = event_lines(&stdout);
    let result = events.pop().unwrap();
    assert_eq!(result["result"]["ended"], "interrupted", "{result}");
    let seqs: Vec<u64> = events
        .iter()
        .map(|event| {
            event["params"]["event_seq"]
                .as_u64()
                .unwrap_or_else(|| panic!("{event}"))
        })
        .collect();
    assert!(
        seqs.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "events missing or out of order: {seqs:?}"
    );
    assert!(
        seqs.first().is_some_and(|first| *first <= before + 1),
        "{seqs:?}"
    );
    assert!(seqs.contains(&last), "{seqs:?}");
    let stall_bytes: usize = stdout
        .lines()
        .skip(1)
        .filter(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| {
                event["params"]["event_seq"]
                    .as_u64()
                    .is_some_and(|seq| seq > before && seq <= last)
            })
        })
        .map(|line| line.len() + 1)
        .sum();
    assert!(
        stall_bytes > PIPE_BYTES,
        "the stall's events took {stall_bytes} bytes, not more than the pipe holds"
    );
    eprintln!(
        "watch stall: {} events in {stall:?}, {stall_bytes} bytes",
        last - before
    );
    test.owner.close().await;
    test.hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_watch_past_every_queue_subscribes_again_and_keeps_watching() {
    let mut test = WatchStall::start().await;
    let warm = test.event_seq().await;
    for _ in 0..WARM_UP_ROUNDS {
        test.round().await;
    }
    let warmed = test.event_seq().await;
    let shortest = test
        .watch
        .until("the warm-up events", |out| {
            String::from_utf8_lossy(out).lines().count() as u64 > 1 + warmed - warm - 1
        })
        .lines()
        .skip(1)
        .map(str::len)
        .min()
        .unwrap();
    // Lines the pipe holds at most, the shortest event line plus newline
    let pipe_margin = PIPE_BYTES / (shortest + 1) + 1;
    let past = OVERFLOW_LAG + u64::try_from(QUEUE_BATCHES + 1 + pipe_margin).unwrap();
    let before = test.event_seq().await;
    test.watch.stall();
    let stalled = Instant::now();
    let last = test.events_past(before, past).await;
    tokio::time::sleep(STALL.saturating_sub(stalled.elapsed())).await;
    let stall = stalled.elapsed();
    test.watch.resume();
    test.watch.until_line("the loss line", |line| {
        line.contains("\"opi-cli.resubscribed\"")
    });
    test.watch.until_line("the new snapshot", |line| {
        serde_json::from_str::<Value>(line).is_ok_and(|line| line.get("snapshot").is_some())
    });
    let after = test.event_seq().await;
    test.round().await;
    test.watch
        .until_line("an event of the new subscription", |line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| {
                event["params"]["event_seq"]
                    .as_u64()
                    .is_some_and(|seq| seq > after)
            })
        });
    test.watch.interrupt();
    let ended = test.watch.ended(BOUND);
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let stdout = ended.stdout();
    let mut events = event_lines(&stdout);
    let result = events.pop().unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["ended"], "interrupted", "{result}");
    let lost_count = assert_loss_then_snapshot(&events, &stdout, &test.id.to_string());
    let shown = events
        .iter()
        .filter(|line| line.get("method").is_some() && line["method"] != "opi-cli.resubscribed")
        .count();
    assert_eq!(
        result["result"]["events"],
        u64::try_from(shown).unwrap(),
        "{result}"
    );
    eprintln!(
        "watch overflow: {} events in {stall:?} past {past} needed (margin {pipe_margin}, shortest line {shortest}), {lost_count} lost",
        last - before
    );
    test.owner.close().await;
    test.hub.shutdown().await;
}
