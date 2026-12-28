//! Target list, search and resolve against in-process opi-hub

mod common;

use common::hub::{
    TARGET, code, hub, hub_with, one_probe, opi_at, pin, recording_hub, stderr, url_of,
};
use common::{document, example, opi};
use serde_json::{Value, json};

/// Built-in catalog floor of 4379 entries at pin
const MIN_CATALOG: usize = 1000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_search_and_resolve_read_the_catalog_and_the_probes_target() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["--json", "target", "list"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let listed = document(&output);
    let targets = listed["result"]["targets"].as_array().unwrap();
    // Check size floor and one entry, catalog is opi-hub tested
    assert!(targets.len() >= MIN_CATALOG, "{} targets", targets.len());
    let entry = targets
        .iter()
        .find(|entry| entry["target"] == TARGET)
        .unwrap_or_else(|| panic!("no {TARGET} in the list"));
    pin(
        "target-list-ok",
        json!({"ok": listed["ok"], "schema": listed["schema"], "entry": entry}),
    );
    let output = opi_at(&url, &["target", "list"]).await;
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("TARGET"), "{text}");
    assert!(text.contains(TARGET), "{text}");
    // Header then one row per entry
    assert_eq!(text.lines().count(), targets.len() + 1);

    // Send text as query, opi-hub decides matches
    let output = opi_at(&url, &["--json", "target", "search", "F072"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let found = document(&output);
    let targets = found["result"]["targets"].as_array().unwrap();
    assert!(!targets.is_empty(), "{found}");
    assert!(
        targets
            .iter()
            .all(|entry| entry["target"].as_str().unwrap().contains("F072")),
        "{found}"
    );
    pin("target-search-ok", found);

    let output = opi_at(&url, &["--json", "target", "resolve"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let resolved = document(&output);
    assert_eq!(resolved["result"]["probe_rs_target"], TARGET, "{resolved}");
    pin("target-resolve-ok", resolved);
    let output = opi_at(&url, &["target", "resolve"]).await;
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.starts_with(&format!("scripted-probe: {TARGET} over ")),
        "{text}"
    );

    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_with_two_probes_needs_one_named_and_probe_picks_it() {
    let hub = hub_with(example("two_probe_worker"), &["success"]).await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["--json", "target", "resolve"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "probe_needed", "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("scripted-probe (serial SCRIPTED)")
            && message.contains("scripted-probe-2 (serial OTHER)"),
        "{message}"
    );

    // Resolve by selector and by serial
    for probe in ["scripted-probe", "SCRIPTED"] {
        let output = opi_at(&url, &["--json", "target", "resolve", "--probe", probe]).await;
        assert_eq!(code(&output), Some(0), "{probe}: {output:?}");
        assert_eq!(document(&output)["result"]["probe_rs_target"], TARGET);
    }

    hub.shutdown().await;
}

/// Stub answers: one probe, internal error for the target calls
fn catalog_errors() -> Vec<(&'static str, Value)> {
    let error = json!({"error": {"code": -32603, "message": "the catalog cannot be read",
        "data": {"code": "internal_error", "action": "stop", "target_state_uncertain": false}}});
    vec![
        ("probe.list", one_probe()),
        ("target.list", error.clone()),
        ("target.search", error.clone()),
        ("target.resolve", error),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_error_exits_with_its_code_mapping() {
    let (url, _) = recording_hub(true, catalog_errors()).await;
    for (words, fixture) in [
        (&["target", "list"][..], "target-list-hub-error"),
        (&["target", "search", "F072"][..], "target-search-hub-error"),
        (&["target", "resolve"][..], "target-resolve-hub-error"),
    ] {
        let mut args = vec!["--json"];
        args.extend(words);
        let output = opi_at(&url, &args).await;
        assert_eq!(code(&output), Some(1), "{words:?}: {output:?}");
        let error = document(&output);
        assert_eq!(error["error"]["code"], -32603, "{error}");
        pin(fixture, error);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hub_exits_3_and_none_can_be_started() {
    for (words, fixture) in [
        (&["target", "list"][..], "target-list-no-hub"),
        (&["target", "search", "F072"][..], "target-search-no-hub"),
        (&["target", "resolve"][..], "target-resolve-no-hub"),
    ] {
        let mut args = vec!["--json"];
        args.extend(words);
        let output = tokio::task::spawn_blocking(move || opi(&args, &[]))
            .await
            .unwrap();
        assert_eq!(code(&output), Some(3), "{words:?}: {output:?}");
        let error = document(&output);
        // Start attempt finds no hub in sandbox
        assert_eq!(error["error"]["name"], "hub_program_not_found", "{error}");
        pin(fixture, error);
    }
}

/// Stub answers: one probe, resolve refused
fn refused_resolve() -> Vec<(&'static str, Value)> {
    let refusal = json!({"error": {"code": -32015, "message": "the target did not answer",
        "data": {"code": "read_failed", "action": "stop", "target_state_uncertain": false}}});
    vec![("probe.list", one_probe()), ("target.resolve", refusal)]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_sends_the_named_transport_and_null_without_the_option() {
    for (extra, sent) in [
        (&[][..], Value::Null),
        (&["--transport", "swd"][..], json!("swd")),
        (&["--transport", "jtag"][..], json!("jtag")),
        (&["--transport", "cjtag"][..], json!("cjtag")),
        (&["--transport", "cjtag_short"][..], json!("cjtag_short")),
    ] {
        let (url, seen) = recording_hub(true, refused_resolve()).await;
        let mut words = vec!["--json", "target", "resolve"];
        words.extend(extra);
        opi_at(&url, &words).await;
        let requests = seen.lock().unwrap().clone();
        let resolve = requests
            .iter()
            .find(|request| request["method"] == "target.resolve")
            .unwrap_or_else(|| panic!("{extra:?}: no target.resolve in {requests:?}"));
        let params = resolve["params"].as_object().unwrap();
        assert!(params.contains_key("transport"), "{extra:?}: {resolve}");
        assert_eq!(params["transport"], sent, "{extra:?}: {resolve}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_with_jtag_answers_over_jtag() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let output = opi_at(&url, &["target", "resolve", "--transport", "jtag"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("scripted-probe: {TARGET} over jtag\n")
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolve_transport_that_is_not_a_wire_name_is_a_usage_error_and_reaches_no_hub() {
    for value in ["SWD", "auto"] {
        let (url, seen) = recording_hub(true, refused_resolve()).await;
        let output = opi_at(&url, &["target", "resolve", "--transport", value]).await;
        assert_eq!(code(&output), Some(2), "{value}: {output:?}");
        let stderr = stderr(&output);
        assert!(
            stderr.contains(&format!("invalid value '{value}' for '--transport"))
                && stderr.contains("opi target resolve --help shows the usage"),
            "{value}: {stderr}"
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "{value}: a Hub call was made"
        );
    }
}

/// opi-hub's own detection text, which ends in a full stop
const DETECTION_FAILED: &str = "Target auto-detection failed.";

/// Error message of a resolve the hub refuses with this reason
async fn resolve_refused_with(reason: &str, action: &str) -> String {
    let refusal = json!({"error": {"code": -32015, "message": DETECTION_FAILED,
        "data": {"code": reason, "action": action, "target_state_uncertain": false}}});
    let answers = vec![("probe.list", one_probe()), ("target.resolve", refusal)];
    let (url, _seen) = recording_hub(true, answers).await;
    let output = opi_at(&url, &["--json", "target", "resolve"]).await;
    let exit = if action == "retry_later" { 11 } else { 4 };
    assert_eq!(code(&output), Some(exit), "{reason}: {output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "detection_failed", "{error}");
    error["message"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_detection_says_how_to_find_the_name_only_when_the_chip_may_be_the_cause() {
    let message = resolve_refused_with("not_detected", "stop").await;
    assert!(
        message.starts_with("Target auto-detection failed;"),
        "{message}"
    );
    assert!(!message.contains(".;"), "{message}");
    assert!(message.contains("`opi target search <part>`"), "{message}");
    assert!(message.contains("--target NAME"), "{message}");

    for (reason, action) in [
        ("unsupported_speed", "stop"),
        ("transport_select_failed", "stop"),
        ("cancelled", "stop"),
        ("permission", "fix_setup"),
        ("probe_in_session", "fix_request"),
        ("probe_reserved", "retry_later"),
    ] {
        let message = resolve_refused_with(reason, action).await;
        assert_eq!(message, DETECTION_FAILED, "{reason}");
    }
}
