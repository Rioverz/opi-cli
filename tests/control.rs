//! Control force against in-process opi-hub, needs scripted worker

mod common;

use std::time::Duration;

use common::hub::{
    TARGET, UNATTENDED_HINT, UNATTENDED_REFUSAL, client, code, controller, hub, opi_at,
    opted_in_hub, stderr, stdout, url_of,
};
use common::{HeldFlash, document, last_document, opi};
use opi_client::Event;
use opi_protocol::OperationPhase;

/// Collect events until control release ends force
async fn changed_until_free(events: &mut opi_client::Events, wait: Duration) -> Vec<Event> {
    let mut seen = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(wait, events.next()).await {
        let free = matches!(&event, Event::ControlChanged(changed) if changed.to.is_none());
        seen.push(event);
        if free {
            break;
        }
    }
    seen
}

/// Collect one-shot write events, holder issued and result only
async fn one_shot_events(events: &mut opi_client::Events, wait: Duration) -> Vec<Event> {
    let mut seen = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(wait, events.next()).await {
        let done = matches!(&event, Event::Operation(operation)
            if operation.phase == OperationPhase::Result);
        seen.push(event);
        if done {
            break;
        }
    }
    let phases: Vec<(OperationPhase, Option<String>)> = seen
        .iter()
        .filter_map(|event| match event {
            Event::Operation(operation) => Some((
                operation.phase.clone(),
                operation
                    .origin
                    .as_ref()
                    .and_then(|origin| origin.client_id.clone()),
            )),
            _ => None,
        })
        .collect();
    let holder = Some("holder".to_owned());
    assert_eq!(
        phases,
        [
            (OperationPhase::Issued, holder.clone()),
            (OperationPhase::Result, holder)
        ],
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, Event::ControlChanged(_))),
        "a one-shot moves no key: {seen:?}"
    );
    seen
}

fn reasons(events: &[Event]) -> Vec<Option<String>> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::ControlChanged(changed) => Some(changed.reason.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_takes_control_from_its_holder_says_why_and_frees_the_session() {
    let hub = opted_in_hub(&["success"]).await;
    let url = url_of(&hub);
    let holder = client(&url, "holder").await;
    let (held, _) = holder
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let id = held.id();
    let watcher = client(&url, "watcher").await;
    let (_, mut events) = watcher.subscribe().await.unwrap();

    let output = opi_at(
        &url,
        &["control", "force", "--reason", "bench reset", "--yes"],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        format!("took control of session {id} from holder (rpc) and released it\n")
    );

    // Reason on seize only, release carries none
    let seen = changed_until_free(&mut events, Duration::from_secs(5)).await;
    let reasons = reasons(&seen);
    assert_eq!(
        reasons
            .iter()
            .filter(|reason| reason.as_deref() == Some("bench reset"))
            .count(),
        1,
        "{seen:?}"
    );
    assert_eq!(reasons.last(), Some(&None), "released last: {seen:?}");
    assert_eq!(controller(&watcher, id).await, None, "released");

    // Old holder write runs as one-shot, no control change
    held.halt(None).await.unwrap();
    let after = one_shot_events(&mut events, Duration::from_secs(5)).await;
    assert_eq!(
        controller(&watcher, id).await,
        None,
        "still free: {after:?}"
    );

    watcher.close().await;
    holder.close().await;
    hub.shutdown().await;
}

/// JSON force result says forced and released
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_json_force_says_it_forced_and_released() {
    let hub = opted_in_hub(&["success"]).await;
    let url = url_of(&hub);
    let holder = client(&url, "holder").await;
    let (held, _) = holder
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();

    let output = opi_at(
        &url,
        &[
            "--json",
            "control",
            "force",
            "--reason",
            "bench reset",
            "--yes",
        ],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = &document(&output)["result"];
    assert_eq!(result["forced"], true, "{result}");
    assert_eq!(result["released"], true, "{result}");
    assert_eq!(result["session_id"], held.id().to_string(), "{result}");
    assert_eq!(
        result["previous_controller"]["client_id"], "holder",
        "{result}"
    );
    assert_eq!(
        result.get("in_flight"),
        Some(&serde_json::Value::Null),
        "{result}"
    );

    holder.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_without_a_reason_a_blank_one_or_a_yes_moves_nothing() {
    let hub = opted_in_hub(&["success"]).await;
    let url = url_of(&hub);
    let holder = client(&url, "holder").await;
    let (held, _) = holder
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let id = held.id();
    let watcher = client(&url, "watcher").await;

    // No reason, clap refuses before opi-hub call
    let output = opi_at(&url, &["--json", "control", "force", "--yes"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(stderr(&output).contains("--reason"), "{output:?}");

    // Blank reason, opi-hub invalid params with exit 2
    let output = opi_at(
        &url,
        &["--json", "control", "force", "--reason", "  ", "--yes"],
    )
    .await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert_eq!(refused["error"]["name"], "invalid_params", "{refused}");
    // Opted-in opi-hub, so reason check refused it, hint still on stderr
    assert_eq!(
        refused["error"]["message"], "reason must be 1 to 200 UTF-8 bytes after trimming",
        "{refused}"
    );
    assert!(stderr(&output).contains(UNATTENDED_HINT), "{output:?}");

    // No terminal and no yes flag, refused before force
    let output = opi_at(&url, &["--json", "control", "force", "--reason", "x"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(
        document(&output)["error"]["name"],
        "confirmation_needed",
        "{output:?}"
    );

    assert_eq!(
        controller(&watcher, id).await.as_deref(),
        Some("holder"),
        "the lease did not move"
    );
    watcher.close().await;
    holder.close().await;
    hub.shutdown().await;
}

/// Yes force on a hub without the opt-in: refusal, hint, lease stays
/// JSON error is the hub error, no hint key
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_yes_force_on_a_hub_without_the_opt_in_is_refused_with_a_hint_and_moves_nothing() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let holder = client(&url, "holder").await;
    let (held, _) = holder
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let id = held.id();
    let watcher = client(&url, "watcher").await;
    let (_, mut events) = watcher.subscribe().await.unwrap();

    let output = opi_at(&url, &["control", "force", "--reason", "r", "--yes"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let text = stderr(&output);
    assert!(text.contains(UNATTENDED_REFUSAL), "{output:?}");
    assert!(
        text.contains(&format!("opi: note: {UNATTENDED_HINT}")),
        "{output:?}"
    );

    let output = opi_at(
        &url,
        &["--json", "control", "force", "--reason", "r", "--yes"],
    )
    .await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = document(&output);
    assert_eq!(
        refused["error"],
        serde_json::json!({
            "code": -32602,
            "name": "invalid_params",
            "message": UNATTENDED_REFUSAL,
            "data": {"code": "invalid_params", "action": "fix_request",
                "target_state_uncertain": false, "origin": "request"},
            "reason": "invalid_params",
            "action": "fix_request",
            "target_state_uncertain": false,
            "origin": "request",
            "detail": null,
        }),
        "{refused}"
    );
    assert!(stderr(&output).contains(UNATTENDED_HINT), "{output:?}");

    let seen = changed_until_free(&mut events, Duration::from_millis(500)).await;
    assert!(reasons(&seen).is_empty(), "no control change: {seen:?}");
    assert_eq!(
        controller(&watcher, id).await.as_deref(),
        Some("holder"),
        "the lease did not move"
    );
    watcher.close().await;
    holder.close().await;
    hub.shutdown().await;
}

/// A force while a flash runs names the flash and who sent it
/// The second holder is not the client of the flash
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_force_during_a_flash_names_the_running_command_and_who_sent_it() {
    let mut held = HeldFlash::start("flasher", true).await;
    let (url, id) = (held.url.clone(), held.id);
    let force = ["control", "force", "--reason", "r", "--yes"];
    let running = |operation: &str| {
        format!(
            "flash.program (operation {operation}) from flasher (rpc) is still running; \
             its result comes as a session.operation event"
        )
    };

    // The client of the flash holds control
    let output = opi_at(&url, &force).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(
        lines[0],
        format!("took control of session {id} from flasher (rpc) and released it")
    );
    let operation = lines[1]
        .strip_prefix("flash.program (operation ")
        .and_then(|rest| rest.split_once(')'))
        .map_or_else(
            || panic!("no running line: {text}"),
            |(operation, _)| operation.to_owned(),
        );
    assert_eq!(lines[1], running(&operation));

    // Another client took control without releasing it
    let taker = client(&url, "taker").await;
    let seize = || async {
        taker
            .session(id)
            .force_control(opi_protocol::ForceApproval::Interactive, "seize test")
            .await
            .unwrap();
    };
    seize().await;
    let output = opi_at(&url, &[&["--json"], &force[..]].concat()).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = &document(&output)["result"];
    assert_eq!(
        result["previous_controller"]["client_id"], "taker",
        "{result}"
    );
    assert_eq!(result["in_flight"]["kind"], "flash.program", "{result}");
    assert_eq!(
        result["in_flight"]["operation_id"].to_string(),
        operation,
        "{result}"
    );
    assert_eq!(
        result["in_flight"]["origin"]["client_id"], "flasher",
        "{result}"
    );

    seize().await;
    let output = opi_at(&url, &force).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        format!(
            "took control of session {id} from taker (rpc) and released it\n{}\n",
            running(&operation)
        )
    );

    let output = held.finish().await;
    assert_eq!(code(&output), Some(0), "{}", stderr(&output));
    let document = last_document(&output);
    assert_eq!(
        document["result"]["operation_id"].to_string(),
        operation,
        "{document}"
    );
    taker.close().await;
    held.hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_on_a_session_no_one_holds_forces_nothing() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let id = common::hub::unowned_session(&url, TARGET, None, true).await;
    let watcher = client(&url, "watcher").await;
    let (_, mut events) = watcher.subscribe().await.unwrap();

    let output = opi_at(&url, &["control", "force", "--reason", "x"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        format!("no one holds control of session {id}; nothing forced\n")
    );
    let output = opi_at(&url, &["--json", "control", "force", "--reason", "x"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = &document(&output)["result"];
    assert_eq!(result["forced"], false, "{result}");
    assert_eq!(
        result.get("in_flight"),
        Some(&serde_json::Value::Null),
        "{result}"
    );

    let seen = changed_until_free(&mut events, Duration::from_millis(500)).await;
    assert!(reasons(&seen).is_empty(), "no control change: {seen:?}");
    watcher.close().await;
    hub.shutdown().await;
}

#[test]
fn no_help_shows_hub_yet_opi_takes_it() {
    for args in [
        &["--help"][..],
        &["hub", "--help"][..],
        &["hub", "status", "--help"][..],
        &["control", "force", "--help"][..],
    ] {
        let output = opi(args, &[]);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("--hub"),
            "{args:?}"
        );
    }
    // Hidden hub flag still read, port 9 closed and no hub started
    let data = common::temp_dir();
    let _key = common::hub::run_folder_key(data.path());
    let output = opi(
        &["--json", "--hub", "wss://127.0.0.1:9", "hub", "status"],
        &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        document(&output)["error"]["name"],
        "hub_unreachable",
        "{output:?}"
    );
}
