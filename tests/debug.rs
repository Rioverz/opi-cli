//! Debug commands and lease helper against in-process opi-hub

mod common;

use common::hub::{
    TARGET, client, closing_hub, code, controller, logging_hub, negotiated_session_answers, opi_at,
    pin, recording_hub, short_reset_negotiate, stderr, unanswered, unowned_session, url_of,
};
use common::{UNCERTAIN_LINE, document, opi, temp_dir};
use opi_client::Session;
use serde_json::Value;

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
