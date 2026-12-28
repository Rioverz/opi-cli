//! Debug commands and lease helper against in-process opi-hub

mod common;

use common::hub::{
    STUB_SESSION, TARGET, accepted, client, closing_hub, code, controller, fake_hub, logging_hub,
    negotiated_session_answers, opi_at, pin, recording_hub, session_answers, short_reset_negotiate,
    stderr, stdout, stub_status, unanswered, unowned_session, url_of,
};
use common::{UNCERTAIN_LINE, document, opi, temp_dir};
use opi_client::Session;
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn halt_on_an_unowned_session_takes_control_halts_and_leaves_it_unowned() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, false).await;

    let output = opi_at(&url, &["--json", "debug", "halt"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let halted = document(&output);
    assert_eq!(halted["result"]["ack"]["ok"], true, "{halted}");
    assert_eq!(halted["result"]["run_state"], "halted", "{halted}");
    pin("debug-halt-ok", halted);
    let commands = std::fs::read_to_string(&log).unwrap();
    assert!(
        commands.lines().any(|line| line.starts_with("halt")),
        "{commands}"
    );

    // Session still unowned after opi-cli exits
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    let sessions = document(&output)["result"]["sessions"].clone();
    assert_eq!(sessions[0]["controller"], Value::Null, "{sessions}");

    let output = opi_at(&url, &["--json", "debug", "stop-reason"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let stopped = document(&output);
    assert_eq!(stopped["result"]["run_state"], "halted", "{stopped}");
    assert_eq!(stopped["result"]["session_id"], id.to_string());
    pin("debug-stop-reason-ok", stopped);

    // Human mode, call result then run state
    for (verb, state) in [("run", "running"), ("halt", "halted"), ("step", "halted")] {
        let output = opi_at(&url, &["debug", verb]).await;
        assert_eq!(code(&output), Some(0), "{verb}: {output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.starts_with(&format!("{verb}: done (operation ")),
            "{text}"
        );
        assert!(text.contains(&format!("session {id} is {state}")), "{text}");
    }
    for verb in ["reset", "reset-halt"] {
        let output = opi_at(&url, &["--json", "debug", verb]).await;
        assert_eq!(code(&output), Some(0), "{verb}: {output:?}");
        assert_eq!(document(&output)["result"]["ack"]["ok"], true);
    }

    hub.shutdown().await;
}

/// Reset with no reply exits 7 warning the target may have changed
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_whose_reply_never_comes_exits_7_flagged_uncertain() {
    let answers =
        negotiated_session_answers(&short_reset_negotiate(), &[("debug.reset", unanswered())]);
    let (url, _) = recording_hub(true, answers).await;

    let output = opi(&["--hub", &url, "debug", "reset"], &[]);
    assert_eq!(code(&output), Some(7), "{output:?}");
    assert_eq!(
        stderr(&output).lines().last(),
        Some(UNCERTAIN_LINE),
        "{output:?}"
    );

    let output = opi(&["--hub", &url, "--json", "debug", "reset"], &[]);
    assert_eq!(code(&output), Some(7), "{output:?}");
    let error = &document(&output)["error"];
    assert_eq!(error["name"], "timeout", "{error}");
    assert_eq!(error["target_state_uncertain"], true, "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lease_helper_releases_on_the_connection_it_used_after_success_and_refusal() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, false).await;
    // Keep connection open so missed release shows as controller
    let kept = client(&url, "kept-open").await;

    let leased = opi_cli::lease::with_control(&kept, id, async |session: &Session<'_>| {
        session.halt(None).await
    })
    .await
    .unwrap();
    assert!(leased.result.ok);
    assert_eq!(leased.release_failure, None);
    assert_eq!(controller(&kept, id).await, None, "released after success");

    // opi-hub refuses call over its cap, still released
    let refused = opi_cli::lease::with_control(&kept, id, async |session: &Session<'_>| {
        session.halt(Some(4751)).await
    })
    .await
    .unwrap_err();
    assert_eq!(refused.name(), "invalid_params", "{refused:?}");
    assert_eq!(controller(&kept, id).await, None, "released after refusal");

    kept.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn halt_while_another_client_holds_control_exits_6_naming_it_and_moves_nothing() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    let gdb = client(&url, "gdb-user").await;
    let (session, _) = gdb
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let before = std::fs::read_to_string(&log).unwrap_or_default();

    let output = opi_at(&url, &["--json", "debug", "halt"]).await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "no_controller", "{refused}");
    assert_eq!(
        refused["error"]["data"]["controller"]["client_id"],
        "gdb-user"
    );
    assert_eq!(refused["error"]["reason"], "no_controller", "{refused}");
    assert_eq!(refused["error"]["action"], "acquire_control", "{refused}");
    assert_eq!(
        refused["error"]["target_state_uncertain"], false,
        "{refused}"
    );
    assert!(refused["error"]["data"]["holder"].is_object(), "{refused}");
    assert!(
        stderr(&output).contains("controlled by gdb-user; nothing was changed"),
        "{output:?}"
    );
    pin("debug-halt-hub-error", refused);
    assert_eq!(
        controller(&gdb, session.id()).await.as_deref(),
        Some("gdb-user"),
        "the lease did not move"
    );
    // Only status reads follow, no changing command
    let after = std::fs::read_to_string(&log).unwrap_or_default();
    let sent = after.strip_prefix(before.as_str()).unwrap_or(&after);
    assert!(
        sent.lines().all(|line| line == "status"),
        "the worker was sent nothing that changes the core: {sent:?}"
    );

    // Unknown session, read refused
    let unknown = format!("sess-{:032x}", 1);
    let output = opi_at(
        &url,
        &["--json", "debug", "stop-reason", "--session", &unknown],
    )
    .await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    pin("debug-stop-reason-hub-error", document(&output));

    gdb.close().await;
    hub.shutdown().await;
}

/// Step on a running core is refused, exits 5 and leaves it running
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_on_a_running_core_exits_5_core_not_halted_and_leaves_it_running() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, false).await;

    let output = opi_at(&url, &["debug", "run"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");

    let output = opi_at(&url, &["--json", "debug", "step"]).await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["ok"], false, "{refused}");
    let error = &refused["error"];
    assert_eq!(error["code"], -32012, "{error}");
    assert_eq!(error["reason"], "core_not_halted", "{error}");
    assert_eq!(error["action"], "fix_request", "{error}");
    assert_eq!(error["target_state_uncertain"], false, "{error}");
    let message = error["message"].as_str().unwrap().to_owned();
    assert!(
        message.starts_with("worker returned core_not_halted"),
        "{error}"
    );
    pin("debug-step-not-halted", refused);

    // Human mode, message then reason and action
    let output = opi_at(&url, &["debug", "step"]).await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    let text = stderr(&output);
    assert!(text.contains(&format!("opi: error: {message}")), "{text}");
    assert!(
        text.lines()
            .any(|line| line == "opi: reason core_not_halted, action fix_request"),
        "{text}"
    );

    // Core still running
    let output = opi_at(&url, &["--json", "session", "status"]).await;
    assert_eq!(
        document(&output)["result"]["run_state"],
        "running",
        "{output:?}"
    );

    // Halted core still steps
    opi_at(&url, &["debug", "halt"]).await;
    let output = opi_at(&url, &["--json", "debug", "step"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        document(&output)["result"]["stop_reason"],
        "step",
        "{output:?}"
    );

    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timeout_over_the_hubs_cap_exits_2_and_the_worker_is_sent_no_halt() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, false).await;

    for verb in ["halt", "reset-halt"] {
        let output = opi_at(&url, &["--json", "debug", verb, "--timeout-ms", "4751"]).await;
        assert_eq!(code(&output), Some(2), "{verb}: {output:?}");
        let refused = document(&output);
        assert_eq!(refused["error"]["name"], "invalid_params", "{refused}");
    }
    let commands = std::fs::read_to_string(&log).unwrap();
    assert!(
        !commands
            .lines()
            .any(|line| line.starts_with("halt") || line.starts_with("reset")),
        "{commands}"
    );

    // opi-hub forwards at cap of 4750 ms
    let output = opi_at(&url, &["--json", "debug", "halt", "--timeout-ms", "4750"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let commands = std::fs::read_to_string(&log).unwrap();
    assert!(
        commands.lines().any(|line| line == "halt 4750"),
        "{commands}"
    );

    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hub_exits_3_for_every_debug_command() {
    for verb in ["halt", "run", "step", "reset", "reset-halt", "stop-reason"] {
        let output = tokio::task::spawn_blocking(move || opi(&["--json", "debug", verb], &[]))
            .await
            .unwrap();
        assert_eq!(code(&output), Some(3), "{verb}: {output:?}");
        let error = document(&output);
        // Debug commands never start a hub
        assert_eq!(error["error"]["name"], "hub_not_running", "{error}");
        match verb {
            "halt" => pin("debug-halt-no-hub", error),
            "stop-reason" => pin("debug-stop-reason-no-hub", error),
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_closed_during_debug_run_is_exit_9_outcome_unknown() {
    let url = closing_hub("debug.run").await;
    let output = opi_at(&url, &["--json", "debug", "run"]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "outcome_unknown", "{error}");
}

/// Address the stub status names as the matched watchpoint
const MATCHED: u64 = 0x2000_0100;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_halt_on_a_core_a_watchpoint_stopped_names_its_address() {
    let mut answers = session_answers();
    for (method, answer) in &mut answers {
        if *method == "session.status" {
            answer["result"]["stop_reason"] = "watchpoint".into();
            answer["result"]["watchpoint_address"] = MATCHED.into();
        }
    }
    let halted = json!({"result": {"ok": true, "operation_id": 5}});
    answers.push(("debug.halt", halted));
    let url = fake_hub(accepted(), answers).await;

    let output = opi_at(&url, &["debug", "halt"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(
        text.ends_with(" is halted, stopped by watchpoint at 0x20000100\n"),
        "{text}"
    );
    let output = opi_at(&url, &["--json", "debug", "halt"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = &document(&output)["result"];
    assert_eq!(result["watchpoint_address"], MATCHED, "{result}");
}

/// Stub hub whose session status is halted for this reason, naming the
/// watchpoint when given
async fn stopped_hub(stop_reason: &str, watchpoint: Option<u64>) -> String {
    let mut status = stub_status("halted", &Value::Null);
    status["stop_reason"] = stop_reason.into();
    if let Some(address) = watchpoint {
        status["watchpoint_address"] = address.into();
    }
    fake_hub(
        accepted(),
        vec![("session.status", json!({"result": status}))],
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_reason_names_the_watchpoint_address_only_when_the_hub_sends_one() {
    for (stop_reason, watchpoint, said) in [
        (
            "watchpoint",
            Some(MATCHED),
            ", stopped by watchpoint at 0x20000100\n",
        ),
        ("watchpoint", None, ", stopped by watchpoint\n"),
        ("breakpoint", None, ", stopped by breakpoint\n"),
        ("breakpoint", Some(MATCHED), ", stopped by breakpoint\n"),
    ] {
        let url = stopped_hub(stop_reason, watchpoint).await;
        let output = opi_at(&url, &["debug", "stop-reason"]).await;
        assert_eq!(code(&output), Some(0), "{stop_reason}: {output:?}");
        let text = stdout(&output);
        assert_eq!(
            text,
            format!("session {STUB_SESSION} is halted{said}"),
            "{stop_reason}"
        );
        let output = opi_at(&url, &["--json", "debug", "stop-reason"]).await;
        assert_eq!(code(&output), Some(0), "{stop_reason}: {output:?}");
        let result = &document(&output)["result"];
        assert_eq!(result["stop_reason"], stop_reason, "{result}");
        assert_eq!(
            result.get("watchpoint_address"),
            watchpoint.map(Value::from).as_ref(),
            "{result}"
        );
    }
}

mod wait_halted {
    //! `opi debug wait-halted` against a scripted stub hub

    use super::common::hub::{
        Requests, STUB_SESSION, closing, code, hub_stopping, methods, notification, opi_at,
        overflowed, pinging_hub, stdout, stub_status, unknown_session, upon, watched,
    };
    use super::common::{document, opi};
    use serde_json::{Value, json};
    use std::process::Output;
    use std::time::{Duration, Instant};

    /// Wait bound of every run that must end on its own
    const LONG_WAIT_MS: &str = "20000";

    /// Wait bound of runs that must time out
    const SHORT_WAIT_MS: &str = "300";

    /// Well under `LONG_WAIT_MS`: the wait ended on what it saw
    const PROMPT: Duration = Duration::from_secs(10);

    /// Stub session status in `run_state`, halted on a breakpoint
    fn status(run_state: &str) -> Value {
        let mut status = stub_status(run_state, &Value::Null);
        if run_state == "halted" {
            status["stop_reason"] = json!("breakpoint");
        }
        status
    }

    /// `session.state_changed` of the stub session into `run_state`
    fn changed(event_seq: u64, run_state: &str) -> Value {
        notification(
            "session.state_changed",
            &json!({"event_seq": event_seq, "session_id": STUB_SESSION,
                "status": status(run_state), "time_ms": 1_000 + event_seq}),
        )
    }

    /// Hub of the one stub session: list, these status answers in turn, subscribes in turn
    async fn hub(statuses: &[Value], subscribes: &[Value]) -> (String, Requests) {
        let mut answers = vec![(
            "session.list",
            json!({"result": {"sessions": [status("running")]}}),
        )];
        answers.extend(
            statuses
                .iter()
                .map(|status| ("session.status", status.clone())),
        );
        answers.extend(
            subscribes
                .iter()
                .map(|watch| ("session.subscribe", watch.clone())),
        );
        pinging_hub(answers).await
    }

    fn answer(status: &Value) -> Value {
        json!({ "result": status })
    }

    async fn wait(url: &str, json: bool, timeout_ms: &str) -> (Output, Duration) {
        let mut words = vec!["debug", "wait-halted", "--timeout-ms", timeout_ms];
        if json {
            words.insert(0, "--json");
        }
        let started = Instant::now();
        let output = opi_at(url, &words).await;
        (output, started.elapsed())
    }

    /// Output of `opi debug stop-reason` on a hub whose status is halted
    async fn stop_reason_of_halted(json: bool) -> Output {
        let (url, _) = hub(&[answer(&status("halted"))], &[watched(&[])]).await;
        let mut words = vec!["debug", "stop-reason"];
        if json {
            words.insert(0, "--json");
        }
        opi_at(&url, &words).await
    }

    /// Exit 0 with the same json and human line as stop-reason on a halted core
    async fn assert_ends_halted(url_for: impl AsyncFn() -> String) {
        let (output, took) = wait(&url_for().await, true, LONG_WAIT_MS).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        assert!(took < PROMPT, "took {took:?}");
        let waited = document(&output);
        assert_eq!(waited["result"]["session_id"], STUB_SESSION, "{waited}");
        assert_eq!(waited["result"]["run_state"], "halted", "{waited}");
        assert_eq!(waited["result"]["stop_reason"], "breakpoint", "{waited}");
        assert_eq!(waited, document(&stop_reason_of_halted(true).await));

        let (output, _) = wait(&url_for().await, false, LONG_WAIT_MS).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        assert_eq!(
            stdout(&output),
            stdout(&stop_reason_of_halted(false).await),
            "{output:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_already_halted_core_ends_the_wait_at_once_as_stop_reason_prints_it() {
        assert_ends_halted(async || hub(&[answer(&status("halted"))], &[watched(&[])]).await.0)
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_core_that_halts_later_ends_the_wait_with_the_halt() {
        assert_ends_halted(async || {
            let later = [upon("session.status"), changed(2, "halted")];
            hub(&[answer(&status("running"))], &[watched(&later)])
                .await
                .0
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_state_that_was_not_read_keeps_the_wait_until_the_halt() {
        assert_ends_halted(async || {
            let later = [
                upon("session.status"),
                changed(2, "unknown"),
                changed(3, "halted"),
            ];
            hub(&[answer(&status("unknown"))], &[watched(&later)])
                .await
                .0
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_halt_on_a_watchpoint_names_its_address() {
        let mut stopped = status("halted");
        stopped["stop_reason"] = json!("watchpoint");
        stopped["watchpoint_address"] = json!(super::MATCHED);
        let (url, _) = hub(&[answer(&stopped)], &[watched(&[])]).await;
        let (output, _) = wait(&url, false, LONG_WAIT_MS).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        assert_eq!(
            stdout(&output),
            format!("session {STUB_SESSION} is halted, stopped by watchpoint at 0x20000100\n")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_halt_between_subscribe_and_status_read_is_still_seen() {
        // The halt notice goes out before the running reply of the status read
        assert_ends_halted(async || {
            let gap = super::common::hub::late(
                &[changed(2, "halted")],
                Duration::from_millis(200),
                &answer(&status("running")),
            );
            hub(&[gap], &[watched(&[])]).await.0
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_halt_of_another_session_does_not_end_the_wait() {
        let mut other = changed(2, "halted");
        for id in ["/params/session_id", "/params/status/session_id"] {
            *other.pointer_mut(id).unwrap() = json!("sess-0000000000000000000000000000002b");
        }
        other["params"]["status"]["stop_reason"] = json!("step");
        let later = [upon("session.status"), other, changed(3, "halted")];
        let (url, _) = hub(&[answer(&status("running"))], &[watched(&later)]).await;
        let (output, _) = wait(&url, true, LONG_WAIT_MS).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let result = &document(&output)["result"];
        assert_eq!(result["session_id"], STUB_SESSION, "{result}");
        assert_eq!(result["stop_reason"], "breakpoint", "{result}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_detached_session_beside_the_open_one_needs_no_session_flag() {
        let mut detached = status("detached");
        detached["session_id"] = json!("sess-0000000000000000000000000000002b");
        let sessions = json!({"result": {"sessions": [detached, status("halted")]}});
        let (url, _) = pinging_hub(vec![
            ("session.list", sessions),
            ("session.status", answer(&status("halted"))),
            ("session.subscribe", watched(&[])),
        ])
        .await;
        let (output, _) = wait(&url, true, LONG_WAIT_MS).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let waited = document(&output);
        assert_eq!(waited["result"]["session_id"], STUB_SESSION, "{waited}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_halt_in_time_exits_7_timeout_and_only_reads_the_hub() {
        let (url, requests) = hub(&[answer(&status("running"))], &[watched(&[])]).await;
        let (output, _) = wait(&url, true, SHORT_WAIT_MS).await;
        assert_eq!(code(&output), Some(7), "{output:?}");
        let error = &document(&output)["error"];
        assert_eq!(error["name"], "timeout", "{error}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains(STUB_SESSION) && message.contains(&format!("{SHORT_WAIT_MS} ms")),
            "{message}"
        );
        let reads = [
            "hub.negotiate",
            "session.list",
            "session.subscribe",
            "session.status",
        ];
        let seen = methods(&requests);
        assert!(
            seen.iter().all(|method| reads.contains(&method.as_str())),
            "{seen:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_core_that_cannot_halt_exits_5_not_halted_with_its_state() {
        for run_state in ["locked_up", "detached", "frozen"] {
            // Read at once, and as a later event of a running core
            let read = hub(&[answer(&status(run_state))], &[watched(&[])]).await.0;
            let later = [upon("session.status"), changed(2, run_state)];
            let event = hub(&[answer(&status("running"))], &[watched(&later)])
                .await
                .0;
            for url in [read, event] {
                let (output, took) = wait(&url, true, LONG_WAIT_MS).await;
                assert_eq!(code(&output), Some(5), "{run_state}: {output:?}");
                assert!(took < PROMPT, "{run_state}: took {took:?}");
                let error = &document(&output)["error"];
                assert_eq!(error["name"], "not_halted", "{error}");
                assert_eq!(error["data"]["run_state"], run_state, "{error}");
                assert!(
                    error["data"]
                        .as_object()
                        .unwrap()
                        .contains_key("stop_reason"),
                    "{error}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lost_subscription_subscribes_and_reads_again() {
        let later = [upon("session.status"), overflowed(2, 3)];
        let (url, requests) = hub(
            &[answer(&status("running")), answer(&status("halted"))],
            &[watched(&later), watched(&[])],
        )
        .await;
        let (output, took) = wait(&url, true, LONG_WAIT_MS).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        assert!(took < PROMPT, "took {took:?}");
        assert_eq!(document(&output)["result"]["run_state"], "halted");
        let seen = methods(&requests);
        let count = |name: &str| seen.iter().filter(|method| *method == name).count();
        assert_eq!(count("session.subscribe"), 2, "{seen:?}");
        assert_eq!(count("session.status"), 2, "{seen:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopping_hub_or_a_closed_stream_ends_the_wait_with_exit_3() {
        for (end, cause) in [(hub_stopping(), "stopping"), (closing(), "closed")] {
            let later = [upon("session.status"), end];
            let (url, _) = hub(&[answer(&status("running"))], &[watched(&later)]).await;
            let (output, took) = wait(&url, true, LONG_WAIT_MS).await;
            assert_eq!(code(&output), Some(3), "{cause}: {output:?}");
            assert!(took < PROMPT, "{cause}: took {took:?}");
            let error = &document(&output)["error"];
            assert_eq!(error["name"], "connection_closed", "{error}");
            assert!(
                error["message"].as_str().unwrap().contains(cause),
                "{error}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_session_answers_as_stop_reason_does() {
        let (url, _) = hub(&[unknown_session()], &[watched(&[])]).await;
        let (waited, _) = wait(&url, true, LONG_WAIT_MS).await;
        let stop = opi_at(&url, &["--json", "debug", "stop-reason"]).await;
        assert_ne!(code(&waited), Some(0), "{waited:?}");
        assert_eq!(code(&waited), code(&stop), "{waited:?} {stop:?}");
        assert_eq!(
            document(&waited)["error"]["name"],
            document(&stop)["error"]["name"],
            "{waited:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_wait_bound_is_1_to_600000_ms() {
        let (url, requests) = hub(&[answer(&status("halted"))], &[watched(&[])]).await;
        for refused in ["0", "600001"] {
            let (output, _) = wait(&url, true, refused).await;
            assert_eq!(code(&output), Some(2), "{refused}: {output:?}");
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains("is not in 1..=600000"), "{error}");
        }
        assert_eq!(methods(&requests), Vec::<String>::new());
        for accepted in ["1", "600000"] {
            let (output, _) = wait(&url, true, accepted).await;
            assert_ne!(code(&output), Some(2), "{accepted}: {output:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_hub_exits_3_hub_not_running() {
        let output = tokio::task::spawn_blocking(|| {
            opi(
                &["--json", "debug", "wait-halted", "--timeout-ms", "1000"],
                &[],
            )
        })
        .await
        .unwrap();
        assert_eq!(code(&output), Some(3), "{output:?}");
        assert_eq!(document(&output)["error"]["name"], "hub_not_running");
    }
}
