//! opi-hub doctor against in-process hub, needs scripted worker

mod common;

use common::hub::{
    TARGET, catalog, code, hub, key_file_of, opi_at, pin, scripted_worker, serve, stdout,
    unowned_session, url_of, worker_config,
};
use common::{document, opi};
use opi_hub::{RpcState, ScriptedDiscoverySource};
use serde_json::{Value, json};

/// Doctor findings from JSON result
fn findings(document: &Value) -> Vec<Value> {
    document["result"]["findings"].as_array().unwrap().clone()
}

/// Doctor result by key file: no fingerprint, path masked for a pin
fn keyed(mut document: Value, url: &str) -> Value {
    let key_file = key_file_of(url).unwrap();
    let hub_key = &mut document["result"]["hub_key"];
    assert_eq!(
        *hub_key,
        json!({"fingerprint": null, "key_file": key_file.to_str().unwrap()})
    );
    hub_key["key_file"] = json!("<key file>");
    document
}

/// The kept members of a doctor document (`findings`, `hub_key`) as the pins hold them
///
/// A failing run carries the document as error.data: the pin's "result" then holds those
/// members of error.data, and its "ok" stays the run's
fn kept(found: &Value) -> Value {
    let result = if found["ok"] == true {
        &found["result"]
    } else {
        &found["error"]["data"]
    };
    json!({
        "ok": found["ok"],
        "result": {"findings": result["findings"], "hub_key": result["hub_key"]},
        "schema": found["schema"],
    })
}

/// Human key line of a doctor run by the test key file
fn key_line(url: &str) -> String {
    format!("hub key file: {}\n", key_file_of(url).unwrap().display())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_scripted_probe_doctor_prints_one_ok_finding_naming_it() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["--json", "doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let found = document(&output);
    let findings = findings(&found);
    assert_eq!(findings.len(), 1, "{found}");
    assert_eq!(findings[0]["kind"], "ok", "{found}");
    assert!(
        findings[0]["message"]
            .as_str()
            .unwrap()
            .contains("scripted-probe"),
        "{found}"
    );
    pin("hub-doctor-ok", keyed(kept(&found), &url));

    // The report names the probe and ends with the key line; an ok finding prints no Finding line
    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(text.starts_with("OPI setup: ready\n"), "{text}");
    assert!(text.contains("Probe: scripted-probe"), "{text}");
    assert!(!text.contains("Finding: "), "{text}");
    assert!(text.ends_with(&key_line(&url)), "{text}");
    hub.shutdown().await;
}

// opi-hub advice when its only probe is held by one of its sessions
const HELD_ADVICE: &str = "A probe is connected but held by a session in this opi-hub: detach that session or use it, then retry.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_only_probe_in_a_session_doctor_reports_it_held() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;

    // One busy_device finding with hub advice, not an available probe
    let output = opi_at(&url, &["--json", "doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let found = document(&output);
    let findings = findings(&found);
    assert_eq!(findings.len(), 1, "{found}");
    assert_eq!(findings[0]["kind"], "busy_device", "{found}");
    assert_eq!(findings[0]["message"], HELD_ADVICE, "{found}");
    pin("hub-doctor-in-session", keyed(kept(&found), &url));

    // Same finding as one line: kind then opi-hub message
    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(
        text.contains(&format!("Finding: busy_device: {HELD_ADVICE}\n")),
        "{text}"
    );
    assert!(text.ends_with(&key_line(&url)), "{text}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_probe_doctor_prints_one_no_device_finding_and_exits_4() {
    // Script discovery, no worker scenario lists zero probes
    let state = RpcState::with_discovery(
        worker_config(scripted_worker(), &["success"]),
        catalog(),
        Box::new(ScriptedDiscoverySource::probes(Vec::new())),
    );
    let hub = serve(state).await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["--json", "doctor"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let found = document(&output);
    assert_eq!(found["error"]["name"], "no_probe", "{found}");
    assert_eq!(found["error"]["action"], "fix_setup", "{found}");
    let kept = kept(&found);
    let findings = kept["result"]["findings"].as_array().unwrap().clone();
    assert_eq!(findings.len(), 1, "{found}");
    assert_eq!(findings[0]["kind"], "no_device", "{found}");
    pin("hub-doctor-no-device", keyed(kept, &url));

    // The hub's message is the fix
    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(4), "{output:?}");
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "Fix: {}\n",
            findings[0]["message"].as_str().unwrap()
        )),
        "{text}"
    );
    assert!(text.ends_with(&key_line(&url)), "{text}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_hub_and_none_to_start_doctor_exits_3_as_probe_list_does() {
    // Doctor tries to start a hub as probe list does and finds none
    let output = tokio::task::spawn_blocking(|| opi(&["--json", "hub", "doctor"], &[]))
        .await
        .unwrap();
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "hub_program_not_found", "{error}");
    pin("hub-doctor-no-hub", error);
}
