//! Flash program and erase on in-process opi-hub, JTAG, no hardware

mod common;

use std::io::Read;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use common::hub::{
    FLASH, FLASH_CLOSED, HUB_DEADLINE, OPERATION_ID, Requests, SCENARIO_CHIP, SHORT_FLASH_IDLE_MS,
    STUB_CONNECTION, STUB_SESSION, TARGET, UNKNOWN_OUTCOME, capabilities, clean_stop, client,
    closing, code, connections_of, control_granted, controller, deadline_stop,
    failing_user_file_hub, flash_answer, flash_operation, flash_progress, hold, hub_stopping,
    image, late, log_lines, logging_hub, negotiated_session_answers, next_tls, opi_at, overflowed,
    params_of, pause, pin, pinged, pinging_hub, recording_hub, requested, scripted_worker,
    session_answers, short_flash_negotiate, state_refusal, stderr, tls_listener, unanswered,
    unowned_session, upon, url_of, warning_lines, watched, worker_config,
};
use common::stall::{BOUND, PIPE_BYTES, STALL, Stalled, stall_hub, unix_ms};
use common::{
    FILL_WAIT, Running, SECOND_SIGNAL_GAP, SIGNAL_MARGIN, UNCERTAIN_LINE, document, ended_within,
    filled, interrupt, opi, opi_command, own_process_group, stderr_of, temp_dir,
};
use opi_cli::out::QUEUE_BATCHES;
use opi_client::Event;
use opi_hub::{CommandDeadlines, SupervisorConfig};
use opi_protocol::MAX_REQUEST_MESSAGE_BYTES;
use opi_protocol::TargetTransport;
use serde_json::{Value, json};

/// F072 main flash size of 128 KiB
const MAIN_FLASH_BYTES: usize = 131_072;
/// Raw bytes of one whole request message: base64 makes them too large to go inline, so only an upload carries them
const OVER_ONE_REQUEST: usize = MAX_REQUEST_MESSAGE_BYTES;
/// Base of the second flash region of scenario second-flash-region
const SECOND_REGION_BASE: &str = "0x08100000";

/// Stdout lines as JSON, events then final document
fn lines(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Check event order, issued, progress, result, rising sequence
fn assert_events_in_order(lines: &[Value], kind: &str) {
    let (events, _) = lines.split_at(lines.len() - 1);
    assert!(!events.is_empty(), "{lines:?}");
    let first = &events[0];
    let last = &events[events.len() - 1];
    assert_eq!(first["method"], "session.operation", "{lines:?}");
    assert_eq!(first["params"]["phase"], "issued", "{lines:?}");
    assert_eq!(first["params"]["operation"]["kind"], kind, "{lines:?}");
    assert_eq!(last["method"], "session.operation", "{lines:?}");
    assert_eq!(last["params"]["phase"], "result", "{lines:?}");
    assert!(
        events[1..events.len() - 1]
            .iter()
            .all(|event| event["method"] == "flash.progress"),
        "{lines:?}"
    );
    let seqs: Vec<u64> = events
        .iter()
        .map(|event| event["params"]["event_seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn program_prints_the_flash_line_then_its_events_in_order_then_the_result() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, Some(TargetTransport::Jtag), true).await;
    let image = image(dir.path());
    let file = image.to_str().unwrap();

    let output = opi_at(
        &url,
        &["--json", "flash", "program", file, "--base-address", FLASH],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    // Flash line first on stderr, stdout stays JSON lines
    assert_eq!(
        stderr(&output).lines().next(),
        Some(format!("{file} -> {TARGET} on probe scripted-probe (serial SCRIPTED)").as_str()),
        "{output:?}"
    );
    let lines = lines(&output);
    assert_events_in_order(&lines, "flash.program");
    let result = lines.last().unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["outcome"], "verified", "{result}");
    assert_eq!(
        result["result"]["affected_address"], 0x0800_0000_u64,
        "{result}"
    );
    pin("flash-program-ok", Value::Array(lines));
    assert!(log_lines(&log).contains(&"flash_program".to_owned()));

    // Human mode, result on stdout, line and events on stderr
    let output = opi_at(
        &url,
        &[
            "flash",
            "program",
            file,
            "--base-address",
            FLASH,
            "--no-verify",
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(
        text.starts_with("flash program: programmed (operation "),
        "{text}"
    );
    assert!(stderr(&output).contains("session.operation "), "{output:?}");

    let observer = client(&url, "observer").await;
    assert_eq!(
        controller(&observer, id).await,
        None,
        "control was released"
    );
    observer.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_flash_prints_each_progress_event_as_stage_and_sizes_on_stderr() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, Some(TargetTransport::Jtag), true).await;
    let image = image(dir.path());
    let file = image.to_str().unwrap();

    let output = opi_at(&url, &["flash", "program", file, "--base-address", FLASH]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let stderr = stderr(&output);
    let progress: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("flash.progress "))
        .collect();
    let expected: Vec<String> = [
        "erase 0 B / 1 B",
        "erase 1 B / 1 B",
        "program 0 B / 1 B",
        "program 1 B / 1 B",
        "verify 0 B / 1 B",
        "verify 1 B / 1 B",
    ]
    .iter()
    .map(|detail| format!("flash.progress {id}: {detail}"))
    .collect();
    assert_eq!(progress, expected, "{stderr}");
    assert!(!stderr.contains("\"bytes_done\""), "{stderr}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_with_bytes_outside_boot_flash_prints_each_hub_warning_on_stderr() {
    let dir = temp_dir();
    let hub = logging_hub("second-flash-region", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    unowned_session(&url, SCENARIO_CHIP, Some(TargetTransport::Jtag), true).await;
    let image = dir.path().join("image.bin");
    std::fs::write(&image, [1, 2, 3, 4]).unwrap();
    let file = image.to_str().unwrap();

    let output = opi_at(
        &url,
        &[
            "--json",
            "flash",
            "program",
            file,
            "--base-address",
            SECOND_REGION_BASE,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = lines(&output).pop().unwrap();
    assert_eq!(result["ok"], true, "{result}");
    let warnings = result["result"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{result}");
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.contains(SECOND_REGION_BASE), "{warning}");
    let expected = vec![format!("opi: warning: {warning}")];
    assert_eq!(warning_lines(&output), expected, "{output:?}");

    let output = opi_at(
        &url,
        &[
            "flash",
            "program",
            file,
            "--base-address",
            SECOND_REGION_BASE,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(
        text.starts_with("flash program: verified (operation "),
        "{text}"
    );
    assert_eq!(warning_lines(&output), expected, "{output:?}");

    // Main flash: no warnings key and no warning line
    let output = opi_at(
        &url,
        &["--json", "flash", "program", file, "--base-address", FLASH],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = lines(&output).pop().unwrap();
    assert!(result["result"].get("warnings").is_none(), "{result}");
    assert_eq!(warning_lines(&output), Vec::<String>::new(), "{output:?}");
    let output = opi_at(&url, &["flash", "program", file, "--base-address", FLASH]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(warning_lines(&output), Vec::<String>::new(), "{output:?}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verify_failed_outcome_exits_8_with_the_hubs_result() {
    let dir = temp_dir();
    let hub = logging_hub("verify-failed-on-program", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    unowned_session(&url, SCENARIO_CHIP, Some(TargetTransport::Jtag), true).await;
    let image = dir.path().join("image.bin");
    std::fs::write(&image, [1, 2, 3, 4]).unwrap();

    let output = opi_at(
        &url,
        &[
            "--json",
            "flash",
            "program",
            image.to_str().unwrap(),
            "--base-address",
            FLASH,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(8), "{output:?}");
    let lines = lines(&output);
    assert_events_in_order(&lines, "flash.program");
    let refused = lines.last().unwrap();
    assert_eq!(refused["error"]["name"], "verify_failed", "{refused}");
    assert_eq!(
        refused["error"]["data"]["outcome"], "verify_failed",
        "{refused}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_whose_reset_failed_exits_9_and_keeps_what_was_written() {
    let dir = temp_dir();
    let hub = logging_hub(
        "reset-fails-after-program",
        &dir.path().join("commands.log"),
    )
    .await;
    let url = url_of(&hub);
    unowned_session(&url, SCENARIO_CHIP, Some(TargetTransport::Jtag), true).await;
    let image = dir.path().join("image.bin");
    std::fs::write(&image, [1, 2, 3]).unwrap();

    let output = opi_at(
        &url,
        &[
            "--json",
            "flash",
            "program",
            image.to_str().unwrap(),
            "--base-address",
            FLASH,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    let refused = lines(&output).pop().unwrap();
    assert_eq!(refused["error"]["code"], -32028, "{refused}");
    let data = &refused["error"]["data"];
    assert!(data["outcome"].is_string(), "{refused}");
    assert!(data["bytes_written"].is_u64(), "{refused}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_extension_or_raw_without_base_exits_2_and_sends_nothing() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, Some(TargetTransport::Jtag), true).await;
    let text = dir.path().join("image.txt");
    let bin = dir.path().join("image.bin");
    for file in [&text, &bin] {
        std::fs::write(file, [0_u8; 4]).unwrap();
    }
    let missing = dir.path().join("missing.hex");
    let folder = dir.path().join("folder.elf");
    std::fs::create_dir(&folder).unwrap();
    let before = log_lines(&log);

    for (file, more, name) in [
        (&text, &[][..], "usage"),
        (&bin, &[], "usage"),
        (&text, &["--format", "raw"], "usage"),
        (&missing, &[], "unreadable_file"),
        (&folder, &[], "unreadable_file"),
    ] {
        let mut args = vec!["--json", "flash", "program", file.to_str().unwrap()];
        args.extend(more);
        let output = opi_at(&url, &args).await;
        assert_eq!(code(&output), Some(2), "{args:?}: {output:?}");
        assert_eq!(document(&output)["error"]["name"], name, "{args:?}");
    }
    assert_eq!(log_lines(&log), before, "the worker was sent nothing");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn erase_without_a_terminal_or_yes_exits_2_and_with_yes_sends_the_status_token() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, Some(TargetTransport::Jtag), true).await;
    let before = log_lines(&log);

    // Test stdin is no terminal
    let output = opi_at(&url, &["--json", "flash", "erase"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "confirmation_needed", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&format!("main flash of {TARGET}")),
        "{refused}"
    );
    let sent: Vec<String> = log_lines(&log)[before.len()..].to_vec();
    assert!(
        sent.iter().all(|line| line == "status"),
        "only status reads: {sent:?}"
    );

    // Success proves token names target, opi-hub refuses others
    let output = opi_at(&url, &["--json", "flash", "erase", "--yes"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stderr(&output).lines().next(),
        Some(
            format!("erase main flash -> {TARGET} on probe scripted-probe (serial SCRIPTED)")
                .as_str()
        ),
        "{output:?}"
    );
    let lines = lines(&output);
    assert_events_in_order(&lines, "flash.erase");
    assert_eq!(lines.last().unwrap()["ok"], true);
    pin("flash-erase-ok", Value::Array(lines));
    assert!(log_lines(&log).contains(&"flash_erase".to_owned()));

    let observer = client(&url, "observer").await;
    assert_eq!(
        controller(&observer, id).await,
        None,
        "control was released"
    );
    observer.close().await;
    hub.shutdown().await;
}

/// Whole F072 main flash in one program call, time printed
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bench_targets_whole_main_flash_goes_through_one_call() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, Some(TargetTransport::Jtag), true).await;
    let image = dir.path().join("whole.bin");
    let bytes: Vec<u8> = (0..MAIN_FLASH_BYTES)
        .map(|at| u8::try_from(at % 251).unwrap())
        .collect();
    std::fs::write(&image, &bytes).unwrap();

    let started = Instant::now();
    let output = opi_at(
        &url,
        &[
            "--json",
            "flash",
            "program",
            image.to_str().unwrap(),
            "--base-address",
            FLASH,
        ],
    )
    .await;
    let took = started.elapsed();
    assert_eq!(code(&output), Some(0), "{output:?}");
    let lines = lines(&output);
    assert_eq!(lines.last().unwrap()["result"]["outcome"], "verified");
    println!("measurement: {MAIN_FLASH_BYTES} bytes raw, one call, exit 0, {took:?} end to end");
    hub.shutdown().await;
}

/// Over the old one-request limit the image goes up by upload and is written whole
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_image_over_the_old_request_limit_is_written_whole_by_upload() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, Some(TargetTransport::Jtag), true).await;
    let image = dir.path().join("large.bin");
    let bytes: Vec<u8> = (0..OVER_ONE_REQUEST)
        .map(|at| u8::try_from(at % 251).unwrap())
        .collect();
    std::fs::write(&image, &bytes).unwrap();

    let output = opi_at(
        &url,
        &[
            "--json",
            "flash",
            "program",
            image.to_str().unwrap(),
            "--base-address",
            FLASH,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = &lines(&output).pop().unwrap()["result"];
    assert_eq!(result["outcome"], "verified", "{result}");
    // The scripted worker reports the length of the file opi-hub staged
    assert_eq!(result["bytes_written"], json!(bytes.len()), "{result}");
    hub.shutdown().await;
}

/// The program names its upload, sends no image inline, and the upload is discarded after
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_names_its_upload_and_discards_it_after() {
    let dir = temp_dir();
    let image = image(dir.path());
    let mut answers = session_answers();
    answers.push(("flash.program", flash_answer("verified", &[])));
    let (url, requests) = recording_hub(true, answers).await;

    let output = opi_at(
        &url,
        &[
            "--json",
            "flash",
            "program",
            image.to_str().unwrap(),
            "--format",
            "raw",
            "--base-address",
            FLASH,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let sent = common::hub::methods(&requests);
    let at = |method: &str| sent.iter().position(|sent| sent == method);
    let (created, program, discarded) = (
        at("upload.create"),
        at("flash.program"),
        at("upload.discard"),
    );
    assert!(
        created.is_some() && created < program && program < discarded,
        "{sent:?}"
    );
    let programs = params_of(&requests, "flash.program");
    assert_eq!(programs.len(), 1, "{programs:?}");
    assert_eq!(
        programs[0]["upload"],
        common::hub::STUB_UPLOAD,
        "{programs:?}"
    );
    assert!(programs[0].get("image").is_none(), "{programs:?}");
    let discards = params_of(&requests, "upload.discard");
    assert_eq!(discards.len(), 1, "{discards:?}");
    assert_eq!(
        discards[0]["upload_id"],
        common::hub::STUB_UPLOAD,
        "{discards:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hub_exits_3_for_both_flash_commands() {
    let dir = temp_dir();
    let image = dir.path().join("image.bin");
    std::fs::write(&image, [0_u8; 4]).unwrap();
    let file = image.to_str().unwrap().to_owned();
    for words in [
        vec!["flash", "program", file.as_str(), "--base-address", FLASH],
        vec!["flash", "erase", "--yes"],
    ] {
        let mut args = vec!["--json".to_owned()];
        args.extend(words.iter().map(|word| (*word).to_owned()));
        let output = tokio::task::spawn_blocking(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            opi(&args, &[])
        })
        .await
        .unwrap();
        assert_eq!(code(&output), Some(3), "{words:?}: {output:?}");
        assert_eq!(
            document(&output)["error"]["name"],
            "hub_not_running",
            "{words:?}"
        );
    }
}

/// Report step of the repeated-progress scenario at the hub pin
const PROGRESS_STEP: Duration = Duration::from_millis(50);
/// Report time of the repeated-progress scenario at the hub pin
const REPORTING_FOR: Duration = Duration::from_secs(30);
/// Flash idle deadline past the scenario, so the hub never stops it
const FLASH_IDLE: Duration = Duration::from_secs(40);
/// Fill time over this share, allowed for reports running late
const REPORT_DRIFT: u32 = 10;
/// Clock skew allowed on one host from opi-hub stamp to test read
const SKEW: Duration = Duration::from_millis(250);

fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap()
}

/// First flash report a subscribed client gets, with its stdout line
async fn first_report(events: &mut opi_client::Events) -> (u64, usize) {
    loop {
        let event = tokio::time::timeout(BOUND, events.next())
            .await
            .expect("a flash report came")
            .expect("the event stream stays open");
        if let Event::FlashProgress(params) = event {
            let time_ms = params.time_ms.expect("the Hub stamps its reports");
            // The line opi-cli prints for this event, newline included
            let line = json!({"method": "flash.progress", "params": serde_json::to_value(&params).unwrap()});
            return (time_ms, line.to_string().len() + 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flash_with_a_stalled_stdout_runs_to_its_result_and_the_stall_is_proven_by_time() {
    let dir = temp_dir();
    let config = SupervisorConfig {
        deadlines: CommandDeadlines {
            flash_idle: Some(FLASH_IDLE),
            ..CommandDeadlines::uniform(HUB_DEADLINE)
        },
        ..worker_config(scripted_worker(), &["repeated-progress"])
    };
    let hub = stall_hub(config, None).await;
    let url = url_of(&hub);
    unowned_session(&url, SCENARIO_CHIP, Some(TargetTransport::Jtag), true).await;
    let observer = client(&url, "observer").await;
    let (_, mut events) = observer.subscribe().await.unwrap();
    let image = image(dir.path());
    let file = image.to_str().unwrap();

    let started_ms = unix_ms();
    let args = [
        "--hub",
        &url,
        "--json",
        "flash",
        "program",
        file,
        "--base-address",
        FLASH,
    ];
    // Stalled before the first event
    let mut run = Stalled::start(&args, false, false);
    let (first_ms, line_bytes) = first_report(&mut events).await;
    let seen_ms = unix_ms();
    assert!(
        (started_ms..=seen_ms).contains(&first_ms),
        "the Hub's time_ms {first_ms} is not on this clock ({started_ms}..={seen_ms})"
    );
    let fill_lines = u32::try_from(PIPE_BYTES.div_ceil(line_bytes)).unwrap();
    let fill_time = PROGRESS_STEP * fill_lines;
    // Each report sleeps one step after its send, so reports run late
    let stall = fill_time + fill_time / REPORT_DRIFT + STALL + SKEW * 2;
    assert!(
        stall < REPORTING_FOR,
        "the stall {stall:?} would outlast the scenario's reports"
    );
    let resume_at = first_ms + ms(stall);
    tokio::time::sleep(Duration::from_millis(resume_at.saturating_sub(unix_ms()))).await;
    assert!(
        run.running(),
        "the flash ended during the stall: {}",
        run.stderr()
    );
    let resume_ms = run.resume();
    let ended = run.ended(REPORTING_FOR + BOUND);
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let stdout = ended.stdout();
    let lines: Vec<&str> = stdout.lines().collect();
    let result: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(result["ok"], true, "{result}");
    let proven_by = resume_ms - ms(STALL) - ms(SKEW);
    let before: usize = lines
        .iter()
        .filter(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| {
                event["params"]["time_ms"]
                    .as_u64()
                    .is_some_and(|time| time <= proven_by)
            })
        })
        .map(|line| line.len() + 1)
        .sum();
    assert!(
        before > PIPE_BYTES,
        "stall not proven: lines stamped by {proven_by} hold {before} bytes, the pipe {PIPE_BYTES}"
    );
    eprintln!(
        "flash stall: line {line_bytes} B, fill {fill_time:?}, stall {stall:?}, {before} B before the proof time, {} lines",
        lines.len()
    );
    observer.close().await;
    hub.shutdown().await;
}

/// Stop cause text of the stub notice
const STOP_CAUSE: &str = "forced=true by connection 3 (cli) authority=holder";

/// Stub hub answering the calls a flash makes before the program,
/// then on the program call sending the stop notice and closing
async fn stopping_flash_hub() -> String {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (listener, url) = tls_listener().await;
    let status = json!({
        "session_id": STUB_SESSION, "run_state": "halted", "controller": null,
        "target": {"probe_rs_target": TARGET, "transport": "swd", "provenance": "builtin"},
        "target_epoch": 1, "stop_reason": null, "detached_reason": null,
    });
    tokio::spawn(async move {
        loop {
            let stream = next_tls(&listener).await;
            let status = status.clone();
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let result = match request["method"].as_str().unwrap_or_default() {
                        "hub.negotiate" => common::hub::accepted(),
                        "session.list" => json!({"sessions": [status]}),
                        "session.status" => status.clone(),
                        "session.subscribe" => json!({"generated_at_ms": 1, "event_seq": 1,
                            "sessions": [{"status": status, "capabilities": capabilities()}]}),
                        "session.acquire_control" => control_granted(),
                        // The image goes up first; the hub stops at the program
                        "upload.create" => json!({"upload_id": common::hub::STUB_UPLOAD}),
                        "upload.append" => json!({"length": 4}),
                        "flash.program" => {
                            let notice = json!({"jsonrpc": "2.0", "method": "hub.stopping",
                                "params": {"stop": {"forced": true,
                                    "caller": {"kind": "connection", "connection_id": 3,
                                        "client_id": "cli"},
                                    "authority": "holder"},
                                    "sessions": [STUB_SESSION]}});
                            socket.send(Message::text(notice.to_string())).await.ok();
                            common::hub::close_stopping(socket).await;
                            break;
                        }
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
async fn a_flash_cut_by_a_hub_stop_exits_9_outcome_unknown_with_the_cause() {
    let dir = temp_dir();
    let image = image(dir.path());
    let file = image.to_str().unwrap();
    let url = stopping_flash_hub().await;

    let output = opi_at(
        &url,
        &["--json", "flash", "program", file, "--base-address", FLASH],
    )
    .await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    let error = lines(&output).pop().unwrap();
    assert_eq!(error["ok"], false, "{error}");
    assert_eq!(error["error"]["name"], "outcome_unknown", "{error}");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("opi-hub stopped: {STOP_CAUSE}")),
        "{error}"
    );
    assert_eq!(error["error"]["target_state_uncertain"], true, "{error}");

    let output = opi_at(&url, &["flash", "program", file, "--base-address", FLASH]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    assert!(
        stderr(&output).contains(&format!("opi-hub stopped: {STOP_CAUSE}")),
        "{output:?}"
    );
}

/// Line opi-cli prints above the user file question, up to the detail
fn user_file_what() -> String {
    format!("the target {TARGET} failed regions_overlap: ")
}

/// Worker flash commands logged after the first `from` lines
fn flash_commands(log: &std::path::Path, from: usize) -> Vec<String> {
    log_lines(log)[from..]
        .iter()
        .filter(|line| line.starts_with("flash_"))
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_refused_for_a_failing_user_file_asks_once_and_with_yes_resends_it_accepted() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let (hub, file) =
        failing_user_file_hub("success", &log, &dir.path().join("user-targets")).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;
    let image = image(dir.path());
    let program = [
        "flash",
        "program",
        image.to_str().unwrap(),
        "--base-address",
        FLASH,
    ];
    let path = file.display().to_string();
    let before = log_lines(&log).len();

    // Test stdin is no terminal, so with no --yes nothing is resent
    let output = opi_at(&url, &program).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let text = stderr(&output);
    for part in [
        user_file_what().as_str(),
        path.as_str(),
        "no terminal to ask on: pass --yes to go ahead; nothing was done",
    ] {
        assert!(text.contains(part), "{part}: {output:?}");
    }
    let mut args = vec!["--json"];
    args.extend(program);
    let output = opi_at(&url, &args).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = lines(&output).pop().unwrap();
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["name"], "confirmation_needed", "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.starts_with(&user_file_what()), "{refused}");
    assert!(message.contains(&path), "{refused}");
    assert_eq!(flash_commands(&log, before), Vec::<String>::new());

    // The refused first request reached no worker: one program in all
    let mut args = program.to_vec();
    args.push("--yes");
    let output = opi_at(&url, &args).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stderr(&output);
    let what = text
        .lines()
        .find(|line| line.starts_with(&user_file_what()))
        .unwrap_or_else(|| panic!("no what line: {output:?}"));
    assert!(what.contains(&path), "{what}");
    assert_eq!(flash_commands(&log, before), ["flash_program"]);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_erase_refused_for_a_failing_user_file_asks_the_erase_question_first_and_with_yes_resends_it_accepted()
 {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let (hub, file) =
        failing_user_file_hub("success", &log, &dir.path().join("user-targets")).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;
    let before = log_lines(&log).len();

    // No terminal: the erase question refuses before any send
    let output = opi_at(&url, &["--json", "flash", "erase"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "confirmation_needed", "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("main flash of {TARGET}")),
        "{refused}"
    );
    assert!(!message.contains(&user_file_what()), "{refused}");
    assert_eq!(flash_commands(&log, before), Vec::<String>::new());

    // One --yes answers both questions, the resend keeps the token
    let output = opi_at(&url, &["flash", "erase", "--yes"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(
        result.starts_with("flash erase: erased (operation "),
        "{result}"
    );
    let text = stderr(&output);
    let what = text
        .lines()
        .find(|line| line.starts_with(&user_file_what()))
        .unwrap_or_else(|| panic!("no what line: {output:?}"));
    assert!(what.contains(&file.display().to_string()), "{what}");
    assert_eq!(flash_commands(&log, before), ["flash_erase"]);
    hub.shutdown().await;
}

/// The region list and the settings line show with --yes and in the refusal
#[tokio::test(flavor = "multi_thread")]
async fn a_full_or_chip_erase_names_its_regions_with_yes_and_when_refused() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;
    let file = image(dir.path());
    let program = [
        "flash",
        "program",
        file.to_str().unwrap(),
        "--base-address",
        FLASH,
        "--chip-erase",
    ];
    for (words, command) in [
        (&["flash", "erase", "--all"][..], "flash_erase"),
        (&program[..], "flash_program"),
    ] {
        let parts = [
            "0x08000000..0x08020000; it cannot be undone",
            "does not clear 0x1fff7800..0x1fff7a10 (OTP)",
            "can also erase chip settings",
        ];
        let before = log_lines(&log).len();
        let output = opi_at(&url, &[&["--json"], words].concat()).await;
        assert_eq!(code(&output), Some(2), "{output:?}");
        let refused = document(&output);
        let message = refused["error"]["message"].as_str().unwrap();
        for part in parts {
            assert!(message.contains(part), "{part:?} not in {message}");
        }
        assert_eq!(flash_commands(&log, before), Vec::<String>::new());

        let output = opi_at(&url, &[words, &["--yes"]].concat()).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let text = stderr(&output);
        for part in parts {
            assert_eq!(text.matches(part).count(), 1, "{part:?} in {text}");
        }
        let sent = flash_commands(&log, before);
        assert!(
            sent.iter().any(|line| line.starts_with(command)),
            "{sent:?}"
        );
    }
    hub.shutdown().await;
}

/// Scripted -32019 user file refusal with its own message
fn user_file_refusal(message: &str) -> Value {
    json!({"error": {"code": -32019, "message": message, "data": {
        "code": "user_file_check_failed", "checks": ["regions_overlap"],
        "check": "regions_overlap", "target_state_uncertain": false,
        "action": "confirm", "origin": "hub",
        "detail": format!("target {TARGET} in /scripted/user-file.yaml: regions overlap")}}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resend_refused_again_fails_exit_6_with_the_second_refusal_and_is_not_sent_a_third_time()
{
    let dir = temp_dir();
    let image = image(dir.path());
    let mut answers = session_answers();
    answers.push(("flash.program", user_file_refusal("first refusal")));
    answers.push(("flash.program", user_file_refusal("second refusal")));
    let (url, requests) = common::hub::recording_hub(true, answers).await;

    let output = opi_at(
        &url,
        &[
            "--json",
            "flash",
            "program",
            image.to_str().unwrap(),
            "--format",
            "raw",
            "--base-address",
            FLASH,
            "--yes",
            "--restore-unwritten",
        ],
    )
    .await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    let error = lines(&output).pop().unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("second refusal"), "{error}");
    assert!(!message.contains("first refusal"), "{error}");
    let programs = common::hub::params_of(&requests, "flash.program");
    assert_eq!(programs.len(), 2, "{programs:?}");
    assert!(
        programs[0].get("accept_failed_checks").is_none(),
        "{programs:?}"
    );
    assert_eq!(
        programs[1]["accept_failed_checks"],
        json!({"target": TARGET, "checks": ["regions_overlap"]}),
        "{programs:?}"
    );
    // The accepted resend keeps the asked options
    for program in &programs {
        assert_eq!(program["restore_unwritten"], true, "{programs:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_program_whose_release_fails_notes_it_once_and_still_asks() {
    let dir = temp_dir();
    let image = image(dir.path());
    let mut answers = session_answers();
    for (method, answer) in &mut answers {
        if *method == "session.release_control" {
            *answer = state_refusal("not_controller", "reacquire");
        }
    }
    answers.push(("flash.program", user_file_refusal("first refusal")));
    let (url, requests) = common::hub::recording_hub(true, answers).await;

    // No terminal and no --yes: the note comes before the question
    let output = opi_at(
        &url,
        &[
            "flash",
            "program",
            image.to_str().unwrap(),
            "--format",
            "raw",
            "--base-address",
            FLASH,
        ],
    )
    .await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let text = stderr(&output);
    assert!(text.contains("no terminal to ask on"), "{output:?}");
    let note = format!("opi: note: control of session {STUB_SESSION} was not released");
    assert_eq!(
        text.lines().filter(|line| line.starts_with(&note)).count(),
        1,
        "{output:?}"
    );
    assert_eq!(params_of(&requests, "flash.program").len(), 1);
    assert_eq!(params_of(&requests, "session.release_control").len(), 1);
}

/// Two opi-hub warning lines of a verify-failed program
const FIRST_WARNING: &str = "image bytes in region scripted-a outside boot flash";
const SECOND_WARNING: &str = "image bytes in region scripted-b outside boot flash";

/// Stderr has an error line, before any warning line
fn error_line_first(output: &Output) -> bool {
    let text = stderr(output);
    let at = |prefix: &str| text.lines().position(|line| line.starts_with(prefix));
    let (error, warning) = (at("opi: error:"), at("opi: warning:"));
    error.is_some() && error < warning
}

/// The two opi-hub warnings as opi-cli prints them
fn hub_warning_lines() -> [String; 2] {
    [
        format!("opi: warning: {FIRST_WARNING}"),
        format!("opi: warning: {SECOND_WARNING}"),
    ]
}

/// JSON then text flash program, hub answers outcome and two warnings
async fn program_answering(outcome: &str) -> [Output; 2] {
    let dir = temp_dir();
    let image = dir.path().join("image.bin");
    std::fs::write(&image, [1, 2, 3, 4]).unwrap();
    let mut answers = session_answers();
    answers.push((
        "flash.program",
        flash_answer(outcome, &[FIRST_WARNING, SECOND_WARNING]),
    ));
    let url = common::hub::scripted_hub(true, answers).await;
    let file = image.to_str().unwrap();
    let program = [
        "flash",
        "program",
        file,
        "--format",
        "raw",
        "--base-address",
        FLASH,
        "--yes",
    ];
    let json_run = opi_at(&url, &[&["--json"][..], &program[..]].concat()).await;
    let text_run = opi_at(&url, &program).await;
    [json_run, text_run]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verify_failed_program_prints_each_hub_warning_once_after_the_error() {
    let expected = hub_warning_lines();
    let [json_run, text_run] = program_answering("verify_failed").await;

    for (json_mode, output) in [(true, json_run), (false, text_run)] {
        assert_eq!(code(&output), Some(8), "{output:?}");
        assert_eq!(warning_lines(&output), expected, "{output:?}");
        // Error line first, then each warning
        assert!(error_line_first(&output), "{}", stderr(&output));
        if json_mode {
            let refused = lines(&output).pop().unwrap();
            assert_eq!(refused["error"]["name"], "verify_failed", "{refused}");
            assert_eq!(
                refused["error"]["data"]["warnings"],
                json!([FIRST_WARNING, SECOND_WARNING]),
                "{refused}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_flash_outcome_exits_9_uncertain_and_prints_each_warning_once() {
    let hub_warnings = hub_warning_lines();
    let [json_run, text_run] = program_answering(UNKNOWN_OUTCOME).await;

    for output in [&json_run, &text_run] {
        assert_eq!(code(output), Some(9), "{output:?}");
        // Uncertain warning first, then each hub warning once
        let warnings = warning_lines(output);
        assert_eq!(warnings.len(), 3, "{output:?}");
        assert_eq!(warnings[0], UNCERTAIN_LINE, "{output:?}");
        assert_eq!(warnings[1..], hub_warnings, "{output:?}");
        let text = stderr(output);
        let error = text.lines().find(|line| line.starts_with("opi: error:"));
        assert!(
            error.is_some_and(|line| line.contains(UNKNOWN_OUTCOME)),
            "{text}"
        );
        assert!(error_line_first(output), "{text}");
    }

    let refused = lines(&json_run).pop().unwrap();
    let error = &refused["error"];
    assert_eq!(error["name"], "flash_outcome_unknown", "{refused}");
    assert_eq!(error["code"], Value::Null, "{refused}");
    assert_eq!(error["action"], Value::Null, "{refused}");
    assert_eq!(error["target_state_uncertain"], true, "{refused}");
    assert_eq!(error["data"]["outcome"], UNKNOWN_OUTCOME, "{refused}");
    assert_eq!(
        error["data"]["warnings"],
        json!([FIRST_WARNING, SECOND_WARNING]),
        "{refused}"
    );
}

/// Start of the message of a flash a signal cut after its request
const INTERRUPTED_AFTER: &str = "the flash was interrupted after its request was sent";
/// Start of the message of a flash whose reply never came
const STOPPED_WAITING: &str = "opi-cli stopped waiting for the flash";
/// Error line of a second signal during a flash
const SECOND_SIGNAL_LINE: &str = "opi: error: a second signal ended opi-cli during the flash";
/// Poll of an exit while stdout is stalled
const EXIT_POLL: Duration = Duration::from_millis(20);

/// Scripted hub and a raw image to flash program on it
struct Scripted {
    url: String,
    requests: Requests,
    file: String,
    _dir: tempfile::TempDir,
}

impl Scripted {
    async fn new(answers: Vec<(&'static str, Value)>) -> Self {
        Self::on(recording_hub(true, answers).await)
    }

    /// As new on a pinging hub, a silent watch outlives the read timeout
    async fn pinging(answers: Vec<(&'static str, Value)>) -> Self {
        Self::on(pinging_hub(answers).await)
    }

    fn on((url, requests): (String, Requests)) -> Self {
        let dir = temp_dir();
        let file = image(dir.path()).to_str().unwrap().to_owned();
        Self {
            url,
            requests,
            file,
            _dir: dir,
        }
    }

    /// Words of a JSON opi-cli run: words, then extra
    fn args<'a>(words: &[&'a str], extra: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["--json"];
        args.extend_from_slice(words);
        args.extend_from_slice(extra);
        args
    }

    /// Args of opi-cli on this hub: --hub url, then words
    fn on_hub<'a>(&'a self, words: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["--hub", self.url.as_str()];
        args.extend_from_slice(words);
        args
    }

    /// Args of a flash program of the image, then extra
    fn program<'a>(&'a self, extra: &[&'a str]) -> Vec<&'a str> {
        let file = self.file.as_str();
        let words = [
            "flash",
            "program",
            file,
            "--format",
            "raw",
            "--base-address",
            FLASH,
        ];
        Self::args(&words, extra)
    }

    /// Args of a flash verify of the image, then extra
    fn verify<'a>(&'a self, extra: &[&'a str]) -> Vec<&'a str> {
        let mut words = self.program(extra);
        words[2] = "verify";
        words
    }

    /// Args of a text flash program of the image, no --json
    fn text_program(&self) -> Vec<&str> {
        let mut words = self.program(&[]);
        words.retain(|word| *word != "--json");
        words
    }

    /// Args of a flash erase, then extra
    fn erase<'a>(extra: &[&'a str]) -> Vec<&'a str> {
        Self::args(&["flash", "erase"], extra)
    }

    /// Requests of method the stub saw
    fn count(&self, method: &str) -> usize {
        params_of(&self.requests, method).len()
    }

    /// Ctrl-C to opi-cli with words once count requests of method came,
    /// then its exit and last stdout line
    async fn interrupted_at(
        &self,
        words: &[&str],
        method: &str,
        count: usize,
    ) -> (Option<i32>, Value) {
        let mut run = Running::interruptible(&self.url, words);
        requested(&self.requests, method, count).await;
        run.signalled(interrupt).await
    }

    /// Ctrl-C to opi-cli with words settle after count requests of method
    /// came, then its exit within bound, last stdout line and stderr
    async fn cut(
        &self,
        words: &[&str],
        at: (&str, usize),
        settle: Duration,
        bound: Duration,
    ) -> Cut {
        let (mut command, _data) = opi_command(&self.on_hub(words));
        own_process_group(&mut command);
        let mut run = Running::of(command.spawn().unwrap());
        requested(&self.requests, at.0, at.1).await;
        tokio::time::sleep(settle).await;
        let signalled = Instant::now();
        run.interrupt();
        let exit = ended_within(&mut run.child, bound, "opi-cli").await;
        let waited = signalled.elapsed();
        let (_, rest) = run.rest().await;
        let document = serde_json::from_str(rest.last().unwrap()).unwrap();
        Cut {
            exit,
            document,
            stderr: stderr_of(&mut run.child),
            waited,
        }
    }

    /// Ctrl-C to a program run once its request came, within the margin
    async fn cut_program(&self) -> Cut {
        let at = ("flash.program", 1);
        self.cut(&self.program(&[]), at, Duration::ZERO, SIGNAL_MARGIN)
            .await
    }

    /// Program run to its end: exit 9 and its last stdout line
    fn unknown(&self, extra: &[&str]) -> Value {
        let output = opi(&self.on_hub(&self.program(extra)), &[]);
        assert_eq!(code(&output), Some(9), "{output:?}");
        lines(&output).pop().unwrap()
    }
}

/// Scripted answers of a flash, then these
fn flash_answers(more: &[(&'static str, Value)]) -> Vec<(&'static str, Value)> {
    let mut answers = session_answers();
    answers.extend_from_slice(more);
    answers
}

/// Scripted answers of a flash, its first control acquire unanswered
fn acquire_unanswered() -> Vec<(&'static str, Value)> {
    let mut answers = session_answers();
    answers.insert(0, ("session.acquire_control", unanswered()));
    answers
}

/// Run cut by a Ctrl-C, exit, last stdout line, stderr, wait
struct Cut {
    exit: Option<i32>,
    document: Value,
    stderr: String,
    waited: Duration,
}

/// Answers of a flash whose watch subscribe sends later, then more
fn watching(later: &[Value], more: &[(&'static str, Value)]) -> Vec<(&'static str, Value)> {
    let mut answers = vec![("session.subscribe", watched(later))];
    answers.extend(flash_answers(more));
    answers
}

/// Answers of a flash whose watch closes with the flash connection
fn watch_closed_with_flash(more: &[(&'static str, Value)]) -> Vec<(&'static str, Value)> {
    watching(&[upon(FLASH_CLOSED), closing()], more)
}

/// Connection id the scripted control grant names
fn own_connection() -> u64 {
    control_granted()["connection_id"].as_u64().unwrap()
}

/// Own end of the scripted program, more holds error or summary
fn own_end(phase: &str, more: Value) -> Value {
    flash_operation("flash.program", phase, own_connection(), more)
}

/// Watch steps of a flash connection close, then the own end
fn after_close(phase: &str, more: Value) -> Vec<Value> {
    vec![upon(FLASH_CLOSED), own_end(phase, more)]
}

/// Failed end data with an action, the flag and a hub code
fn coded_failure(action: &str, uncertain: bool, code: i32) -> Value {
    json!({"error": {"code": "target_lost", "action": action, "target_state_uncertain": uncertain},
        "error_code": code})
}

/// Program run cut after its request, the watch sending later
async fn cut_with(later: &[Value]) -> (Scripted, Cut) {
    let hub = Scripted::new(watching(later, &[("flash.program", unanswered())])).await;
    let cut = hub.cut_program().await;
    assert_eq!(hub.count("session.release_control"), 0);
    (hub, cut)
}

/// Erase run cut after its request, the watch then sending end
async fn cut_erase_with(end: Value) -> Cut {
    let later = [upon(FLASH_CLOSED), end];
    let hub = Scripted::new(watching(&later, &[("flash.erase", unanswered())])).await;
    let cut = hub
        .cut(
            &Scripted::erase(&["--yes"]),
            ("flash.erase", 1),
            Duration::ZERO,
            SIGNAL_MARGIN,
        )
        .await;
    assert_eq!(hub.count("session.release_control"), 0);
    cut
}

/// Message of a flash cancelled before writing began
const CANCELLED_UNCHANGED: &str =
    "the flash was cancelled before writing began; the target is unchanged";
/// Start of either note after the Ctrl-C
const CUT_NOTE: &str = "opi: note: Ctrl-C came after";
/// Note of a flash that completed after the Ctrl-C
const COMPLETED_NOTE: &str = "opi: note: Ctrl-C came after writing began and the flash completed";
/// Start of the message of a failed end after the Ctrl-C
const EVENT_FAILED: &str = "the flash failed after the interrupt";
/// Wait bound after the Ctrl-C on the scripted status, no flash step
///
/// computed: `HubBounds::FROZEN.flash_call_bound(None)` is 142.07 s
const WAIT_BOUND: Duration = Duration::from_secs(142);
/// Run bound of the no-end test, the wait bound plus margin
const NO_END_RUN_BOUND: Duration = Duration::from_secs(150);
/// Own progress this long after the cut, inside the wait bound
const CUT_LAG: Duration = Duration::from_secs(110);
/// Own result this long after the cut, only inside restarted bound
const RESULT_LAG: Duration = Duration::from_secs(200);
/// Gap between the two drain batches
const DRAIN_GAP: Duration = Duration::from_secs(1);
/// Recorded once opi-cli read both drain batches
const BATCHES_READ: &str = "both batches read";
/// Recorded once opi-cli read its own end
const END_READ: &str = "own end read";
/// Wait after the end was read before the Ctrl-C, so the flash took it
const DRAIN_SETTLE: Duration = Duration::from_secs(5);

/// Progress events of one drain batch, one fits the queue, two do not
fn drain_batch() -> u64 {
    opi_protocol::OVERFLOW_LAG * 3 / 4
}

/// Cut run that exits 9 with the interrupted-after document
fn assert_cut_unknown(cut: &Cut) {
    assert_eq!(cut.exit, Some(9), "{}", cut.document);
    assert_unknown(&cut.document, INTERRUPTED_AFTER);
}

/// Cut run that exits 0 with the outcome verified
fn assert_verified(cut: &Cut) {
    assert_eq!(cut.exit, Some(0), "{}", cut.document);
    assert_eq!(
        cut.document["result"]["outcome"], "verified",
        "{}",
        cut.document
    );
}

/// Document of a flash a signal ended before its request
fn assert_interrupted(exit: Option<i32>, document: &Value) {
    assert_eq!(exit, Some(10), "{document}");
    assert_eq!(document["ok"], false, "{document}");
    let error = &document["error"];
    assert_eq!(error["name"], "interrupted", "{document}");
    assert_eq!(
        error["message"], "flash interrupted: nothing was flashed",
        "{document}"
    );
}

/// Document of a flash whose outcome is unknown, target flagged
fn assert_unknown(document: &Value, start: &str) {
    assert_eq!(document["ok"], false, "{document}");
    assert_eq!(document["error"]["name"], "outcome_unknown", "{document}");
    assert_eq!(
        document["error"]["target_state_uncertain"], true,
        "{document}"
    );
    let message = document["error"]["message"].as_str().unwrap();
    assert!(message.starts_with(start), "{document}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flash_whose_reply_never_comes_exits_9_flagged_and_sends_no_release() {
    let hub = Scripted::new(negotiated_session_answers(
        &short_flash_negotiate(),
        &[("flash.program", unanswered())],
    ))
    .await;

    assert_unknown(&hub.unknown(&[]), STOPPED_WAITING);
    assert_eq!(hub.count("session.release_control"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_resend_whose_reply_never_comes_exits_9_flagged() {
    let hub = Scripted::new(negotiated_session_answers(
        &short_flash_negotiate(),
        &[
            ("flash.program", user_file_refusal("first refusal")),
            ("flash.program", unanswered()),
        ],
    ))
    .await;

    assert_unknown(&hub.unknown(&["--yes"]), STOPPED_WAITING);
    assert_eq!(hub.count("flash.program"), 2);
    assert_eq!(hub.count("session.release_control"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flash_whose_connection_drops_exits_9_flagged() {
    let hub = Scripted::new(flash_answers(&[("flash.program", Value::Null)])).await;

    assert_unknown(&hub.unknown(&[]), "the connection failed during the call");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_flash_request_exits_9_and_sends_no_release() {
    let hub = Scripted::new(watch_closed_with_flash(&[("flash.program", unanswered())])).await;

    let (exit, document) = hub
        .interrupted_at(&hub.program(&[]), "flash.program", 1)
        .await;
    assert_eq!(exit, Some(9), "{document}");
    assert_unknown(&document, INTERRUPTED_AFTER);
    assert_eq!(hub.count("session.release_control"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_cancelled_end_exits_10_unflagged() {
    let (_, cut) = cut_with(&after_close("cancelled", json!({}))).await;

    let error = &cut.document["error"];
    assert_eq!(cut.exit, Some(10), "{}", cut.document);
    assert_eq!(error["name"], "operation_cancelled", "{error}");
    assert_eq!(error["target_state_uncertain"], false, "{error}");
    assert_eq!(error["data"]["target_state_uncertain"], false, "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with(CANCELLED_UNCHANGED),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_deadline_stop_end_exits_10_unflagged() {
    let stop = json!({"error": deadline_stop()});
    let (_, cut) = cut_with(&after_close("cancelled", stop)).await;

    let error = &cut.document["error"];
    assert_eq!(cut.exit, Some(10), "{}", cut.document);
    assert_eq!(error["name"], "operation_cancelled", "{error}");
    assert_eq!(error["data"]["action"], "retry_later", "{error}");
    assert_eq!(error["data"]["target_state_uncertain"], false, "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_verified_end_exits_0_with_the_outcome_and_a_note() {
    let summary = json!({"summary": {"outcome": "verified", "bytes_written": 4}});
    let (_, cut) = cut_with(&after_close("result", summary)).await;

    assert_verified(&cut);
    assert_eq!(
        cut.document["result"]["operation_id"], OPERATION_ID,
        "{}",
        cut.document
    );
    assert!(cut.stderr.contains(COMPLETED_NOTE), "{}", cut.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_verify_failed_end_exits_8() {
    let summary = json!({"summary": {"outcome": "verify_failed"}});
    let (_, cut) = cut_with(&after_close("result", summary)).await;

    assert_eq!(cut.exit, Some(8), "{}", cut.document);
    assert!(!cut.stderr.contains(CUT_NOTE), "{}", cut.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_failed_end_flagged_uncertain_exits_9_with_the_hub_code() {
    let failed = json!({"error": {"code": "flash_outcome_unknown", "action": "check_target",
        "target_state_uncertain": true}, "summary": {"outcome": "programmed"}});
    let (_, cut) = cut_with(&after_close("result", failed)).await;

    let error = &cut.document["error"];
    assert_eq!(cut.exit, Some(9), "{}", cut.document);
    assert_eq!(error["name"], "outcome_unknown", "{error}");
    assert_eq!(error["data"]["code"], "flash_outcome_unknown", "{error}");
    assert_eq!(error["target_state_uncertain"], true, "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_cancelled_end_flagged_uncertain_exits_9_flagged() {
    let stop = json!({"error": {"code": "cancelled", "action": "check_target",
        "target_state_uncertain": true}});
    let (_, cut) = cut_with(&after_close("cancelled", stop)).await;

    assert_cut_unknown(&cut);
    assert_eq!(
        cut.document["error"]["data"]["code"], "cancelled",
        "{}",
        cut.document
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_failed_end_not_flagged_exits_9_unflagged_naming_the_word()
{
    let failed = json!({"error": deadline_stop()});
    let (_, cut) = cut_with(&after_close("result", failed)).await;

    let error = &cut.document["error"];
    assert_eq!(cut.exit, Some(9), "{}", cut.document);
    assert_eq!(error["name"], "outcome_unknown", "{error}");
    assert_eq!(error["data"]["target_state_uncertain"], false, "{error}");
    assert_eq!(error["data"]["code"], "deadline_exceeded", "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.starts_with(EVENT_FAILED), "{error}");
    assert!(message.contains("deadline_exceeded"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_failed_end_and_a_known_code_exits_as_the_reply() {
    let failed = coded_failure("check_target", false, -32010);
    let (_, cut) = cut_with(&after_close("result", failed)).await;

    let error = &cut.document["error"];
    assert_eq!(cut.exit, Some(4), "{}", cut.document);
    assert_eq!(error["code"], -32010, "{error}");
    assert_eq!(error["name"], "transport_loss", "{error}");
    assert_eq!(error["data"]["action"], "check_target", "{error}");
    assert!(
        error["message"].as_str().unwrap().starts_with(EVENT_FAILED),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_failed_end_and_a_known_code_flagged_uncertain_exits_9_by_its_code_name()
 {
    let failed = coded_failure("check_target", true, -32010);
    let (_, cut) = cut_with(&after_close("result", failed)).await;

    let error = &cut.document["error"];
    assert_eq!(cut.exit, Some(9), "{}", cut.document);
    assert_eq!(error["code"], -32010, "{error}");
    assert_eq!(error["name"], "transport_loss", "{error}");
    assert_eq!(error["target_state_uncertain"], true, "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_failed_end_and_a_known_code_and_a_retry_later_action_exits_11()
 {
    let failed = coded_failure("retry_later", false, -32010);
    let (_, cut) = cut_with(&after_close("result", failed)).await;

    assert_eq!(cut.exit, Some(11), "{}", cut.document);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_failed_end_and_a_no_controller_code_exits_6() {
    let failed = coded_failure("acquire_control", false, -32011);
    let (_, cut) = cut_with(&after_close("result", failed)).await;

    assert_eq!(cut.exit, Some(6), "{}", cut.document);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_failed_end_and_an_unknown_code_exits_9_outcome_unknown() {
    let failed = coded_failure("check_target", false, -32099);
    let (_, cut) = cut_with(&after_close("result", failed)).await;

    let error = &cut.document["error"];
    assert_eq!(cut.exit, Some(9), "{}", cut.document);
    assert_eq!(error["name"], "outcome_unknown", "{error}");
    assert_eq!(error["code"], Value::Null, "{error}");
    assert_eq!(error["data"]["code"], "target_lost", "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_an_erase_request_with_a_failed_end_and_a_known_code_exits_as_the_reply() {
    let failed = coded_failure("check_target", false, -32010);
    let cut = cut_erase_with(flash_operation(
        "flash.erase",
        "result",
        own_connection(),
        failed,
    ))
    .await;

    let error = &cut.document["error"];
    assert_eq!(cut.exit, Some(4), "{}", cut.document);
    assert_eq!(error["name"], "transport_loss", "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_cancelled_end_and_a_code_still_exits_10() {
    for (code, uncertain, exit) in [(-32010, false, 10), (-32022, false, 10), (-32010, true, 9)] {
        let stop = coded_failure("check_target", uncertain, code);
        let (_, cut) = cut_with(&after_close("cancelled", stop)).await;

        if uncertain {
            assert_cut_unknown(&cut);
            continue;
        }
        assert_eq!(cut.exit, Some(exit), "{code}: {}", cut.document);
        assert_eq!(
            cut.document["error"]["name"], "operation_cancelled",
            "{code}: {}",
            cut.document
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_an_unknown_outcome_word_gives_unknown_flash_outcome() {
    let summary = json!({"summary": {"outcome": UNKNOWN_OUTCOME}});
    let (_, cut) = cut_with(&after_close("result", summary)).await;

    let error = &cut.document["error"];
    assert_eq!(error["name"], "flash_outcome_unknown", "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_request_with_a_bare_result_exits_9_outcome_unknown() {
    let (_, cut) = cut_with(&after_close("result", json!({}))).await;

    assert_cut_unknown(&cut);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_an_erase_request_with_a_cancelled_end_exits_10() {
    let end = flash_operation(
        "flash.erase",
        "cancelled",
        own_connection(),
        json!({"error": clean_stop()}),
    );
    let cut = cut_erase_with(end).await;

    assert_eq!(cut.exit, Some(10), "{}", cut.document);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_an_erase_request_with_an_erased_end_exits_0_with_the_outcome_and_a_note() {
    let end = flash_operation(
        "flash.erase",
        "result",
        own_connection(),
        json!({"summary": {"outcome": "erased"}}),
    );
    let cut = cut_erase_with(end).await;

    assert_eq!(cut.exit, Some(0), "{}", cut.document);
    assert_eq!(
        cut.document["result"]["outcome"], "erased",
        "{}",
        cut.document
    );
    assert!(cut.stderr.contains(COMPLETED_NOTE), "{}", cut.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_end_of_another_connection_is_skipped() {
    let other = flash_operation(
        "flash.program",
        "cancelled",
        own_connection() + 1,
        json!({"error": clean_stop()}),
    );
    let verified = own_end("result", json!({"summary": {"outcome": "verified"}}));
    let (_, cut) = cut_with(&[upon(FLASH_CLOSED), other, verified]).await;

    assert_verified(&cut);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overflow_on_the_watch_before_the_end_exits_9() {
    let cancelled = own_end("cancelled", json!({"error": clean_stop()}));
    let (_, cut) = cut_with(&[upon(FLASH_CLOSED), overflowed(1, 2), cancelled]).await;

    assert_cut_unknown(&cut);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_end_within_the_wait_bound_exits_9() {
    let hub = Scripted::pinging(watching(&[], &[("flash.program", unanswered())])).await;

    let cut = hub
        .cut(
            &hub.program(&[]),
            ("flash.program", 1),
            Duration::ZERO,
            NO_END_RUN_BOUND,
        )
        .await;
    assert_cut_unknown(&cut);
    assert!(cut.waited >= WAIT_BOUND, "{:?}", cut.waited);
    assert_eq!(hub.count("session.release_control"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stopping_on_the_watch_before_the_end_exits_9() {
    let cancelled = own_end("cancelled", json!({"error": clean_stop()}));
    let (_, cut) = cut_with(&[upon(FLASH_CLOSED), hub_stopping(), cancelled]).await;

    assert_cut_unknown(&cut);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watch_subscribes_before_the_flash_request_on_its_own_connection() {
    let verified = ("flash.program", flash_answer("verified", &[]));
    let hub = Scripted::new(watching(&[], &[verified])).await;

    let output = opi(&hub.on_hub(&hub.program(&["--yes"])), &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let flash = connections_of(&hub.requests, "flash.program")[0];
    let requests = hub.requests.lock().unwrap();
    let sent = requests
        .iter()
        .position(|request| request["method"] == "flash.program")
        .unwrap();
    assert!(
        requests[..sent]
            .iter()
            .any(|request| request["method"] == "session.subscribe"
                && request[STUB_CONNECTION] != flash),
        "{requests:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_watch_subscribe_flashes_as_today() {
    let refused = (
        "session.subscribe",
        json!({"error": {"code": -32603, "message": "internal error", "data": {
            "code": "internal", "action": "stop", "target_state_uncertain": false,
            "origin": "hub"}}}),
    );
    let answers = |flash: Value| {
        let mut answers = vec![refused.clone()];
        answers.extend(flash_answers(&[("flash.program", flash)]));
        answers
    };
    let hub = Scripted::new(answers(flash_answer("verified", &[]))).await;
    let output = opi(&hub.on_hub(&hub.program(&[])), &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let document = lines(&output).pop().unwrap();
    assert_eq!(document["result"]["outcome"], "verified", "{document}");

    let hub = Scripted::new(answers(unanswered())).await;
    let cut = hub.cut_program().await;
    assert_cut_unknown(&cut);
    assert_eq!(hub.count("session.release_control"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_drained_during_the_flash_keeps_its_end_past_the_queue_size() {
    let batch = drain_batch();
    let progress = |from: u64| {
        (from..from + batch).map(|seq| flash_progress(seq, OPERATION_ID, seq, 2 * batch))
    };
    let mut later = vec![upon("flash.program")];
    later.extend(progress(2));
    later.push(pause(DRAIN_GAP));
    later.extend(progress(2 + batch));
    later.push(pinged(BATCHES_READ));
    later.extend(after_close(
        "result",
        json!({"summary": {"outcome": "verified"}}),
    ));
    let hub = Scripted::new(watching(&later, &[("flash.program", unanswered())])).await;

    let cut = hub
        .cut(
            &hub.program(&[]),
            (BATCHES_READ, 1),
            Duration::ZERO,
            SIGNAL_MARGIN,
        )
        .await;
    assert_verified(&cut);
    assert_eq!(hub.count("session.release_control"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_end_read_before_the_ctrl_c_is_reported_at_once() {
    let verified = own_end("result", json!({"summary": {"outcome": "verified"}}));
    let later = [upon("flash.program"), verified, pinged(END_READ)];
    let hub = Scripted::new(watching(&later, &[("flash.program", unanswered())])).await;

    let cut = hub
        .cut(
            &hub.program(&[]),
            (END_READ, 1),
            DRAIN_SETTLE,
            SIGNAL_MARGIN,
        )
        .await;
    assert_verified(&cut);
    assert!(cut.stderr.contains(COMPLETED_NOTE), "{}", cut.stderr);
    assert_eq!(hub.count("session.release_control"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_after_the_accepted_resend_reports_its_cancelled_end() {
    let later = after_close("cancelled", json!({"error": clean_stop()}));
    let hub = Scripted::new(watching(
        &later,
        &[
            ("flash.program", user_file_refusal("first refusal")),
            ("flash.program", unanswered()),
        ],
    ))
    .await;

    let cut = hub
        .cut(
            &hub.program(&["--yes"]),
            ("flash.program", 2),
            Duration::ZERO,
            SIGNAL_MARGIN,
        )
        .await;
    assert_eq!(cut.exit, Some(10), "{}", cut.document);
    let flash = connections_of(&hub.requests, "flash.program")[0];
    let watches: Vec<u64> = connections_of(&hub.requests, "session.subscribe")
        .into_iter()
        .filter(|connection| *connection != flash)
        .collect();
    assert_eq!(watches.len(), 1, "{watches:?}");
    // Release of the refused send only, none after the Ctrl-C
    assert_eq!(hub.count("session.release_control"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_end_after_progress_inside_the_restarted_bound_is_reported() {
    let later = [
        upon("flash.program"),
        own_end("issued", json!({})),
        upon(FLASH_CLOSED),
        pause(CUT_LAG),
        flash_progress(3, OPERATION_ID, 1, 4),
        pause(RESULT_LAG.checked_sub(CUT_LAG).unwrap()),
        own_end("result", json!({"summary": {"outcome": "verified"}})),
    ];
    let hub = Scripted::pinging(watching(&later, &[("flash.program", unanswered())])).await;

    let cut = hub
        .cut(
            &hub.program(&[]),
            ("flash.program", 1),
            Duration::ZERO,
            RESULT_LAG + SIGNAL_MARGIN,
        )
        .await;
    assert_verified(&cut);
    assert!(cut.waited >= RESULT_LAG, "{:?}", cut.waited);
    assert_eq!(hub.count("session.release_control"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_while_taking_control_ends_interrupted_exit_10() {
    let hub = Scripted::new(acquire_unanswered()).await;

    let args = hub.program(&[]);
    let (exit, document) = hub
        .interrupted_at(&args, "session.acquire_control", 1)
        .await;
    assert_interrupted(exit, &document);
    assert_eq!(hub.count("flash.program"), 0);
    assert_eq!(hub.count("session.release_control"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_between_a_refused_send_and_the_resend_ends_interrupted_exit_10() {
    let hub = Scripted::new(flash_answers(&[
        ("session.acquire_control", unanswered()),
        ("flash.program", user_file_refusal("first refusal")),
    ]))
    .await;

    let args = hub.program(&["--yes"]);
    let (exit, document) = hub
        .interrupted_at(&args, "session.acquire_control", 2)
        .await;
    assert_interrupted(exit, &document);
    assert_eq!(hub.count("flash.program"), 1);
    assert_eq!(hub.count("session.release_control"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_while_an_erase_takes_control_ends_interrupted_exit_10() {
    let hub = Scripted::new(acquire_unanswered()).await;

    let args = Scripted::erase(&["--yes"]);
    let (exit, document) = hub
        .interrupted_at(&args, "session.acquire_control", 1)
        .await;
    assert_interrupted(exit, &document);
    assert_eq!(hub.count("flash.erase"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_while_picking_the_session_ends_interrupted_exit_10() {
    for method in ["session.list", "session.status"] {
        for erase in [false, true] {
            let mut answers = session_answers();
            answers.insert(0, (method, unanswered()));
            let hub = Scripted::new(answers).await;

            let args = if erase {
                Scripted::erase(&["--yes"])
            } else {
                hub.program(&["--yes"])
            };
            let (exit, document) = hub.interrupted_at(&args, method, 1).await;
            assert_interrupted(exit, &document);
            assert_eq!(hub.count("session.acquire_control"), 0, "{method}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_while_the_image_goes_up_ends_interrupted_exit_10() {
    let mut answers = session_answers();
    answers.insert(0, ("upload.append", unanswered()));
    let hub = Scripted::new(answers).await;

    let args = hub.program(&["--yes"]);
    let (exit, document) = hub.interrupted_at(&args, "upload.append", 1).await;
    assert_interrupted(exit, &document);
    assert_eq!(hub.count("session.acquire_control"), 0);
    assert_eq!(hub.count("flash.program"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_while_connecting_ends_a_flash_interrupted_exit_10() {
    let hub = Scripted::new(vec![("hub.negotiate", unanswered())]).await;

    let (exit, document) = hub
        .interrupted_at(&hub.program(&[]), "hub.negotiate", 1)
        .await;
    assert_interrupted(exit, &document);
    assert_eq!(common::hub::methods(&hub.requests), ["hub.negotiate"]);
}

/// Own issued operation of flash, then progress past a stalled pipe
fn stalling_events() -> Vec<Value> {
    let issued = flash_operation(
        "flash.program",
        "issued",
        own_connection(),
        json!({"event_seq": 1}),
    );
    // A line is longer than 64 bytes, so these overfill pipe and queue
    let reports = PIPE_BYTES / 64 + QUEUE_BATCHES * 2;
    let reports = u64::try_from(reports).unwrap();
    let progress = (0..reports).map(|seq| flash_progress(seq + 2, OPERATION_ID, seq, reports));
    std::iter::once(issued).chain(progress).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_ctrl_c_during_a_flash_exits_9_flagged_at_once_with_stdout_stalled() {
    let hub = Scripted::new(flash_answers(&[(
        "flash.program",
        hold(&stalling_events()),
    )]))
    .await;

    let mut run = Stalled::start(&hub.on_hub(&hub.program(&[])), false, false);
    requested(&hub.requests, "flash.program", 1).await;
    run.filled().await;
    run.interrupt();
    std::thread::sleep(SECOND_SIGNAL_GAP);
    run.interrupt();
    // Exit while stdout is still stalled, error line never waits on it
    let started = Instant::now();
    while run.running() {
        assert!(
            started.elapsed() < SIGNAL_MARGIN,
            "opi still ran with stdout stalled: {}",
            run.stderr()
        );
        std::thread::sleep(EXIT_POLL);
    }
    let ended = run.ended(BOUND);
    assert_eq!(ended.code, Some(9), "{}", ended.stderr);
    for line in [SECOND_SIGNAL_LINE, UNCERTAIN_LINE] {
        assert!(ended.stderr.contains(line), "{}", ended.stderr);
    }
    // Stall proven: the writer never reached the final document
    assert!(
        !ended.stdout().contains(r#""ok":false"#),
        "{}",
        ended.stdout()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_ctrl_c_during_a_text_flash_exits_9_at_once_with_stderr_stalled() {
    let hub = Scripted::new(flash_answers(&[(
        "flash.program",
        hold(&stalling_events()),
    )]))
    .await;
    // Text mode, so the progress lines go to stderr
    let (mut command, _data) = opi_command(&hub.on_hub(&hub.text_program()));
    own_process_group(&mut command);
    // Stderr never read, so the writer blocks on it
    let (mut unread, writer) = std::io::pipe().unwrap();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(writer.try_clone().unwrap())
        .spawn()
        .unwrap();
    // The command holds a write end too
    drop(command);
    requested(&hub.requests, "flash.program", 1).await;
    filled(writer).await;
    interrupt(&child);
    tokio::time::sleep(SECOND_SIGNAL_GAP).await;
    interrupt(&child);
    let exit = ended_within(&mut child, SIGNAL_MARGIN, "opi-cli").await;
    assert_eq!(exit, Some(9));
    let mut stderr = String::new();
    unread.read_to_string(&mut stderr).unwrap();
    // Stall proven: the full pipe held the error line back
    assert!(!stderr.contains(SECOND_SIGNAL_LINE), "{stderr}");
}

/// Late flash answer, past three client flash bounds
const LATE_RESULT: Duration = Duration::from_millis(3 * SHORT_FLASH_IDLE_MS);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flash_whose_progress_was_lost_notes_it_once_and_waits_for_the_late_result() {
    let answer = late(
        &[overflowed(3, 8)],
        LATE_RESULT,
        &flash_answer("verified", &[]),
    );
    let hub = Scripted::new(negotiated_session_answers(
        &short_flash_negotiate(),
        &[("flash.program", answer)],
    ))
    .await;
    let note = "opi: note: progress events were lost\n";
    let text = opi(&hub.on_hub(&hub.text_program()), &[]);
    assert_eq!(code(&text), Some(0), "{text:?}");
    assert_eq!(stderr(&text).matches(note).count(), 1, "{text:?}");
    let json = opi(&hub.on_hub(&hub.program(&[])), &[]);
    assert_eq!(code(&json), Some(0), "{json:?}");
    assert_eq!(stderr(&json).matches(note).count(), 1, "{json:?}");
    let mut stdout = lines(&json);
    let result = stdout.pop().unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["outcome"], "verified", "{result}");
    assert!(
        stdout
            .iter()
            .all(|line| line["method"] != "session.subscription_overflowed"),
        "{stdout:?}"
    );
}

/// Default budget, so late result stays inside client flash bound
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flash_whose_watch_closes_before_a_late_result_still_ends() {
    let answer = late(&[], LATE_RESULT, &flash_answer("verified", &[]));
    let hub = Scripted::new(watching(&[closing()], &[("flash.program", answer)])).await;
    let output = opi(&hub.on_hub(&hub.program(&[])), &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(
        !stderr(&output).contains("progress events were lost"),
        "{output:?}"
    );
    let result = lines(&output).pop().unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["outcome"], "verified", "{result}");
}

/// opi-cli on a terminal stdin cut by Ctrl-C at its question
///
/// what: start of the stderr line above the question
#[cfg(target_os = "linux")]
async fn cut_at_question(args: &[&str], what: &str) -> (Option<i32>, Value) {
    let (mut command, _data) = common::opi_command(args);
    let (leader, follower) = common::terminal_stdin();
    command.stdin(follower);
    common::own_process_group(&mut command);
    let mut child = command.spawn().unwrap();
    // Only child holds opi-cli side of terminal
    drop(command);
    let stderr = common::stdout_lines(child.stderr.take().unwrap());
    let stdout = common::stdout_lines(child.stdout.take().unwrap());
    let asked = common::line_until(&stderr, common::RUN_BOUND, |line| line.starts_with(what));
    assert!(asked.is_ok(), "no question on stderr: {asked:?}");
    common::interrupt(&child);
    // The question unanswered, the terminal still open
    let exit = common::ended_within(&mut child, SIGNAL_MARGIN, "opi-cli").await;
    drop(leader);
    let last = stdout.iter().last().expect("a final document");
    (exit, serde_json::from_str(&last).unwrap())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_at_the_user_file_question_ends_interrupted_exit_10_at_once() {
    let refused = ("flash.program", user_file_refusal("first refusal"));
    let hub = Scripted::new(flash_answers(&[refused])).await;

    let (exit, document) = cut_at_question(&hub.on_hub(&hub.program(&[])), &user_file_what()).await;
    assert_interrupted(exit, &document);
    assert_eq!(hub.count("flash.program"), 1);
    assert_eq!(hub.count("session.release_control"), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_at_the_chip_erase_question_ends_interrupted_exit_10_at_once() {
    let hub = Scripted::new(session_answers()).await;

    let words = hub.on_hub(&hub.program(&["--chip-erase"]));
    let (exit, document) = cut_at_question(&words, "This chip erase of").await;
    assert_interrupted(exit, &document);
    assert_eq!(hub.count("session.acquire_control"), 0);
    assert_eq!(hub.count("flash.program"), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_at_the_erase_question_ends_interrupted_exit_10_at_once() {
    let hub = Scripted::new(session_answers()).await;

    let what = "This erases the main flash of";
    let (exit, document) = cut_at_question(&hub.on_hub(&Scripted::erase(&[])), what).await;
    assert_interrupted(exit, &document);
    assert_eq!(hub.count("session.acquire_control"), 0);
}

/// Hub refusal of `restore_unwritten` on a flash that erases only the whole chip
const WHOLE_CHIP_ONLY: &str = "restore_unwritten is not supported on this target: its flash erases only the whole chip, so the bytes to keep would be erased before they are read; nothing was erased";

/// flash.program params of one raw program run with extra words
async fn program_params(extra: &[&str]) -> Value {
    let verified = ("flash.program", flash_answer("verified", &[]));
    let scripted = Scripted::new(flash_answers(&[verified])).await;
    let output = opi(&scripted.on_hub(&scripted.program(extra)), &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let mut programs = params_of(&scripted.requests, "flash.program");
    assert_eq!(programs.len(), 1, "{programs:?}");
    programs.remove(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_unwritten_is_sent_true_with_the_flag_and_left_out_without_it() {
    let asked = program_params(&["--restore-unwritten"]).await;
    assert_eq!(asked["restore_unwritten"], true, "{asked}");
    let plain = program_params(&[]).await;
    assert!(plain.get("restore_unwritten").is_none(), "{plain}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whole_chip_erase_refusal_of_restore_unwritten_shows_the_hubs_reason() {
    // Message as the hub words a typed worker error
    let message = format!("worker returned unsupported_operation: {WHOLE_CHIP_ONLY}");
    let refusal = json!({"error": {"code": -32012, "message": message,
        "data": {"code": "unsupported_operation", "action": "fix_request",
            "target_state_uncertain": false, "detail": WHOLE_CHIP_ONLY}}});
    for json in [true, false] {
        let scripted = Scripted::new(flash_answers(&[("flash.program", refusal.clone())])).await;
        let mut words = scripted.program(&["--restore-unwritten"]);
        if !json {
            words.retain(|word| *word != "--json");
        }
        let output = opi(&scripted.on_hub(&words), &[]);
        assert_eq!(code(&output), Some(5), "{output:?}");
        let shown = if json {
            lines(&output).pop().unwrap().to_string()
        } else {
            stderr(&output)
        };
        assert!(shown.contains("unsupported_operation"), "{output:?}");
        assert!(shown.contains(WHOLE_CHIP_ONLY), "{output:?}");
        let programs = params_of(&scripted.requests, "flash.program");
        assert_eq!(programs.len(), 1, "{programs:?}");
        assert_eq!(programs[0]["restore_unwritten"], true, "{programs:?}");
    }
}

/// Stderr line of a session whose named target has another core than the chip
const CORE_MISMATCH_LINE: &str = "identity warning: core_mismatch";

/// Scripted answers of a flash on a session whose target carries this identity warning
fn flash_answers_warned(
    warning: &Value,
    more: &[(&'static str, Value)],
) -> Vec<(&'static str, Value)> {
    let mut answers = flash_answers(more);
    for (method, answer) in &mut answers {
        let status = match *method {
            "session.list" => &mut answer["result"]["sessions"][0],
            "session.status" => &mut answer["result"],
            _ => continue,
        };
        status["target"]["identity_warning"] = warning.clone();
    }
    answers
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flash_under_a_core_mismatch_warns_once_on_stderr_and_still_runs() {
    let verified = ("flash.program", flash_answer("verified", &[]));
    let erased = ("flash.erase", flash_answer("erased", &[]));
    let compared = ("flash.verify", flash_answer("verified", &[]));
    for json in [true, false] {
        for (warning, shown) in [
            (json!("core_mismatch"), 1),
            (json!("identity_unverified"), 0),
            (Value::Null, 0),
        ] {
            let more = [verified.clone(), erased.clone(), compared.clone()];
            let hub = Scripted::new(flash_answers_warned(&warning, &more)).await;
            for (mut words, method) in [
                (hub.program(&["--yes"]), "flash.program"),
                (Scripted::erase(&["--yes"]), "flash.erase"),
                (hub.verify(&[]), "flash.verify"),
            ] {
                words.retain(|word| json || *word != "--json");
                let output = opi(&hub.on_hub(&words), &[]);
                assert_eq!(code(&output), Some(0), "{method} {warning}: {output:?}");
                assert_eq!(hub.count(method), 1, "{method} {warning}");
                let text = stderr(&output);
                let warned = text
                    .lines()
                    .filter(|line| line.ends_with(CORE_MISMATCH_LINE))
                    .count();
                assert_eq!(warned, shown, "{method} {warning}: {text}");
                assert!(
                    !String::from_utf8_lossy(&output.stdout).contains(CORE_MISMATCH_LINE),
                    "{method} {warning}: {output:?}"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_core_mismatch_is_told_before_the_flash_is_confirmed_or_answered() {
    let mismatch = json!("core_mismatch");
    let place = |text: &str, part: &str| text.lines().position(|line| line.contains(part));

    // Test stdin is no terminal, so the erase stops at its question
    let hub = Scripted::new(flash_answers_warned(&mismatch, &[])).await;
    let output = opi(&hub.on_hub(&["flash", "erase"]), &[]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(hub.count("flash.erase"), 0);
    let text = stderr(&output);
    let warned = place(&text, CORE_MISMATCH_LINE);
    assert!(warned.is_some(), "{text}");
    assert!(warned < place(&text, "no terminal to ask on"), "{text}");

    // The hub refuses the program: its answer comes after the warning
    let refused = ("flash.program", user_file_refusal("first refusal"));
    let hub = Scripted::new(flash_answers_warned(&mismatch, &[refused])).await;
    let output = opi(&hub.on_hub(&hub.text_program()), &[]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    let text = stderr(&output);
    let warned = place(&text, CORE_MISMATCH_LINE);
    assert!(warned.is_some(), "{text}");
    assert!(warned < place(&text, "no terminal to ask on"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_erase_of_all_flash_or_a_range_tells_a_core_mismatch_after_its_flash_line() {
    let hub = Scripted::new(flash_answers_warned(&json!("core_mismatch"), &[])).await;
    for area in [
        &["--all"][..],
        &["--start", "0x08000000", "--end", "0x08000800"],
    ] {
        // Test stdin is no terminal, so the erase stops at its question
        let output = opi(&hub.on_hub(&[&["flash", "erase"], area].concat()), &[]);
        assert_eq!(code(&output), Some(2), "{area:?}: {output:?}");
        let text = stderr(&output);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].contains(" -> "), "{area:?}: {text}");
        assert!(lines[1].ends_with(CORE_MISMATCH_LINE), "{area:?}: {text}");
        assert!(text.contains("no terminal to ask on"), "{area:?}: {text}");
    }
    assert_eq!(hub.count("flash.erase"), 0);
}

/// Start of the message of a verify cut before its end is known
const VERIFY_INTERRUPTED: &str = "the verify was interrupted after its request was sent; nothing was written to flash, but the core may be reset or halted.";

/// Verify answered with outcome and two warnings, JSON then text run
async fn verify_answering(outcome: &str) -> (Scripted, [Output; 2]) {
    let answer = flash_answer(outcome, &[FIRST_WARNING, SECOND_WARNING]);
    let hub = Scripted::new(flash_answers(&[("flash.verify", answer)])).await;
    let words = hub.verify(&[]);
    let runs = [&words[..], &words[1..]].map(|words| opi(&hub.on_hub(words), &[]));
    (hub, runs)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verify_that_matches_exits_0_and_asks_for_no_write() {
    let (hub, [json_run, text_run]) = verify_answering("verified").await;
    for output in [&json_run, &text_run] {
        assert_eq!(code(output), Some(0), "{output:?}");
        assert_eq!(warning_lines(output), hub_warning_lines(), "{output:?}");
    }
    let result = lines(&json_run).pop().unwrap();
    assert_eq!(result["result"]["outcome"], "verified", "{result}");
    let shown = String::from_utf8(text_run.stdout).unwrap();
    assert!(
        shown.starts_with("flash verify: verified (operation "),
        "{shown}"
    );
    let asked = params_of(&hub.requests, "flash.verify");
    assert_eq!(asked.len(), 2, "{asked:?}");
    for verify in &asked {
        assert!(verify.get("accept_failed_checks").is_none(), "{verify}");
        assert_eq!(verify["base_address"], 0x0800_0000, "{verify}");
        assert_eq!(verify["upload"], common::hub::STUB_UPLOAD, "{verify}");
    }
    for method in ["flash.program", "flash.erase"] {
        assert_eq!(hub.count(method), 0, "{method}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verify_that_differs_exits_8_says_so_and_shows_each_warning() {
    let (_, [json_run, text_run]) = verify_answering("verify_failed").await;
    let differs = "the target's flash does not match the image; nothing was written";
    for output in [&json_run, &text_run] {
        assert_eq!(code(output), Some(8), "{output:?}");
        assert_eq!(warning_lines(output), hub_warning_lines(), "{output:?}");
    }
    let error = &lines(&json_run).pop().unwrap()["error"];
    assert_eq!(error["name"], "verify_failed", "{error}");
    assert_eq!(error["message"], differs, "{error}");
    assert!(stderr(&text_run).contains(differs), "{text_run:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verify_with_no_usable_image_exits_2_and_sends_nothing() {
    let hub = Scripted::new(flash_answers(&[])).await;
    let dir = temp_dir();
    let text = dir.path().join("image.txt");
    std::fs::write(&text, [0_u8; 4]).unwrap();
    let missing = dir.path().join("missing.hex");
    for (file, name) in [
        (hub.file.as_str(), "usage"),
        (text.to_str().unwrap(), "usage"),
        (missing.to_str().unwrap(), "unreadable_file"),
    ] {
        let words = Scripted::args(&["flash", "verify", file], &[]);
        let output = opi(&hub.on_hub(&words), &[]);
        assert_eq!(code(&output), Some(2), "{file}: {output:?}");
        assert_eq!(document(&output)["error"]["name"], name, "{file}");
    }
    assert_eq!(hub.count("flash.verify"), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verify_refused_for_a_failing_user_file_asks_and_with_yes_resends_it_accepted() {
    use std::io::Write;

    let answers = || {
        flash_answers(&[
            ("flash.verify", user_file_refusal("first refusal")),
            ("flash.verify", flash_answer("verified", &[])),
        ])
    };
    let hub = Scripted::new(answers()).await;
    let (mut command, _data) = opi_command(&hub.on_hub(&hub.verify(&[])));
    let (leader, follower) = common::terminal_stdin();
    command.stdin(follower);
    std::fs::File::from(leader.try_clone().unwrap())
        .write_all(b"n\n")
        .unwrap();
    let output = command.output().unwrap();
    drop(leader);
    assert_eq!(code(&output), Some(2), "{output:?}");
    let question =
        "Verify anyway? The answer may be wrong if the target file does not fit this chip. [y/N] ";
    assert!(stderr(&output).contains(question), "{output:?}");
    assert_eq!(hub.count("flash.verify"), 1);

    let hub = Scripted::new(answers()).await;
    let output = opi(&hub.on_hub(&hub.verify(&["--yes"])), &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let asked = params_of(&hub.requests, "flash.verify");
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].get("accept_failed_checks").is_none(), "{asked:?}");
    assert_eq!(
        asked[1]["accept_failed_checks"],
        json!({"target": TARGET, "checks": ["regions_overlap"]}),
        "{asked:?}"
    );
}

/// Verify run cut by a Ctrl-C after its request, the watch sending later
async fn cut_verify_with(later: &[Value]) -> Cut {
    let hub = Scripted::new(watching(later, &[("flash.verify", unanswered())])).await;
    let at = ("flash.verify", 1);
    hub.cut(&hub.verify(&[]), at, Duration::ZERO, SIGNAL_MARGIN)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_during_a_verify_reports_its_end_in_the_words_of_a_verify() {
    let failed = json!({"error": {"code": "synthetic", "action": "check_target",
        "target_state_uncertain": true}});
    let differs = json!({"summary": {"outcome": "verify_failed"}});
    let note = "opi: note: Ctrl-C came after the verify began and it completed";
    for (phase, more, exit, message) in [
        (
            "cancelled",
            json!({}),
            10,
            "the verify was cancelled before it began; the target is unchanged",
        ),
        (
            "result",
            differs,
            8,
            "the target's flash does not match the image; nothing was written",
        ),
        (
            "result",
            failed,
            9,
            "the verify failed after the interrupt: synthetic; nothing was written to flash",
        ),
    ] {
        let end = flash_operation("flash.verify", phase, own_connection(), more);
        let cut = cut_verify_with(&[upon(FLASH_CLOSED), end]).await;
        assert_eq!(cut.exit, Some(exit), "{}", cut.document);
        let told = cut.document["error"]["message"].as_str().unwrap();
        assert!(told.starts_with(message), "{told}");
        // A compare that ended may have lost a warning, the others did not end
        assert_eq!(cut.stderr.contains(note), exit == 8, "{}", cut.stderr);
    }

    let summary = json!({"summary": {"outcome": "verified"}});
    let end = flash_operation("flash.verify", "result", own_connection(), summary);
    let cut = cut_verify_with(&[upon(FLASH_CLOSED), end]).await;
    assert_verified(&cut);
    assert!(cut.stderr.contains(note), "{}", cut.stderr);

    let cut = cut_verify_with(&[upon(FLASH_CLOSED), closing()]).await;
    assert_eq!(cut.exit, Some(9), "{}", cut.document);
    assert_unknown(&cut.document, VERIFY_INTERRUPTED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verify_whose_reply_never_comes_exits_9_and_says_nothing_was_written() {
    let hub = Scripted::new(negotiated_session_answers(
        &short_flash_negotiate(),
        &[("flash.verify", unanswered())],
    ))
    .await;
    let output = opi(&hub.on_hub(&hub.verify(&[])), &[]);
    assert_eq!(code(&output), Some(9), "{output:?}");
    let document = lines(&output).pop().unwrap();
    assert_unknown(&document, "opi-cli stopped waiting for the verify");
    let message = document["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("; nothing was written to flash"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_ctrl_c_during_a_verify_names_the_verify() {
    let hub = Scripted::new(flash_answers(&[("flash.verify", hold(&stalling_events()))])).await;
    let mut run = Stalled::start(&hub.on_hub(&hub.verify(&[])), false, false);
    requested(&hub.requests, "flash.verify", 1).await;
    tokio::time::sleep(FILL_WAIT).await;
    run.interrupt();
    std::thread::sleep(SECOND_SIGNAL_GAP);
    run.interrupt();
    let ended = run.ended(BOUND);
    assert_eq!(ended.code, Some(9), "{}", ended.stderr);
    let line = "opi: error: a second signal ended opi-cli during the verify; nothing was written";
    assert!(ended.stderr.contains(line), "{}", ended.stderr);
}
