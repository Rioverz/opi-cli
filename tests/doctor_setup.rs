//! opi doctor, the whole-setup check: exits, --json document and text parts
//!
//! In-process hubs are reached by --hub, so they are the remote case
//! (never started here); the local cases run an install with a real hub

mod common;

use std::path::Path;

use common::hub::{
    TARGET, catalog, code, hub, methods, opi_at, recording_hub, scripted_worker, serve, stderr,
    stdout, unowned_session, url_of, worker_config,
};
use common::install::{Hub, Install};
use common::{document, hub_log_dir, opi};
use opi_cli::life::HUB_OUTPUT_LOG;
use opi_hub::{
    ConnectionState, DiscoveryFailure, HubServerTask, ProbeRecord, RpcState,
    ScriptedDiscoverySource,
};
use opi_protocol::{HUB_LOG_FILE, RPC_API_VERSION};
use serde_json::{Value, json};

/// The scripted hub's one probe
const SCRIPTED_PROBE: &str = "scripted-probe";
/// Retry line of every failed doctor run
const RETRY: &str = "Retry: opi doctor";
/// Action of every exit 4 doctor failure
const FIX_SETUP: &str = "fix_setup";
/// Exit of a doctor run with no usable probe
const NO_USABLE_PROBE: i32 = 4;
/// Exit of a doctor run whose hub is not there
const HUB_FAILURE: i32 = 3;
/// Log folder a stub hub reports
const STUB_LOG_DIR: &str = "/stub-hub/logs";

/// Session id a stub hub gives as the holder
const HOLDER: &str = "sess-00000000000000000000000000000007";
/// Access word of a free probe on this host, rights are checked on Linux only
const FREE: &str = if cfg!(target_os = "linux") {
    "allowed"
} else {
    "not_checked"
};

/// Probe record a scripted discovery lists
fn record(selector: &str, state: ConnectionState) -> ProbeRecord {
    ProbeRecord {
        selector: selector.into(),
        serial: Some(format!("SN-{selector}")),
        firmware: None,
        capabilities: vec!["swd".into(), "cmsis-dap".into()],
        connection_state: state,
    }
}

/// In-process hub whose discovery gives source's answer
async fn discovering(source: ScriptedDiscoverySource) -> HubServerTask {
    serve(RpcState::with_discovery(
        worker_config(scripted_worker(), &["success"]),
        catalog(),
        Box::new(source),
    ))
    .await
}

/// Exit and --json document of one opi run against url
async fn json_run(url: &str, words: &[&str]) -> (Option<i32>, Value) {
    let mut args = vec!["--json"];
    args.extend_from_slice(words);
    let output = opi_at(url, &args).await;
    (code(&output), document(&output))
}

/// The hub's own log, `hub.log` in the log folder hub status gives
async fn hub_log_of(url: &str) -> String {
    let (exit, status) = json_run(url, &["hub", "status"]).await;
    assert_eq!(exit, Some(0), "{status}");
    let log_dir = status["result"]["log_dir"]
        .as_str()
        .expect("hub status names its log folder");
    Path::new(log_dir)
        .join(HUB_LOG_FILE)
        .to_str()
        .unwrap()
        .to_owned()
}

/// Lines of out that start with prefix
fn lines_from<'a>(out: &'a str, prefix: &str) -> Vec<&'a str> {
    out.lines()
        .filter(|line| line.starts_with(prefix))
        .collect()
}

/// Line under Next on how to find a chip name
const IDENTIFY_LINE: &str = "Or name the chip: `opi target search <part>` finds its name, then \
     add --target NAME. Some chips need it";

/// The one line of out that starts with prefix
fn line_from<'a>(out: &'a str, prefix: &str) -> &'a str {
    let found = lines_from(out, prefix);
    assert_eq!(found.len(), 1, "one {prefix:?} line in:\n{out}");
    found[0]
}

/// D4 members every doctor document has, on success and as exit 4 data
fn assert_document_members(doctor: &Value) {
    for member in [
        "status", "hub", "probes", "findings", "hub_key", "hub_log", "next",
    ] {
        assert!(doctor.get(member).is_some(), "no {member} in {doctor}");
    }
    for member in ["version", "api_version", "endpoint", "started", "remote"] {
        assert!(
            doctor["hub"].get(member).is_some(),
            "no hub.{member} in {doctor}"
        );
    }
    assert!(doctor["hub"]["started"].is_boolean(), "{doctor}");
    assert!(doctor["probes"].is_array(), "{doctor}");
    // findings and hub_key keep today's shape
    for finding in doctor["findings"].as_array().unwrap() {
        assert!(
            finding["kind"].is_string() && finding["message"].is_string(),
            "{doctor}"
        );
    }
    assert!(doctor["hub_key"].get("fingerprint").is_some(), "{doctor}");
    assert!(doctor["hub_key"].get("key_file").is_some(), "{doctor}");
    assert!(doctor["hub_log"]["path"].is_string(), "{doctor}");
}

/// Exit 4 document: ok false, the name, `fix_setup` on top, the doctor
/// document as data (with no second action member)
fn assert_setup_failure(exit: Option<i32>, found: &Value, name: &str) -> Value {
    assert_eq!(exit, Some(NO_USABLE_PROBE), "{found}");
    assert_eq!(found["ok"], false, "{found}");
    assert_eq!(found["error"]["name"], name, "{found}");
    assert_eq!(found["error"]["action"], FIX_SETUP, "{found}");
    assert!(
        found["error"]["message"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "{found}"
    );
    let data = found["error"]["data"].clone();
    assert!(
        data.get("action").is_none(),
        "action only at the top: {found}"
    );
    assert_document_members(&data);
    assert_eq!(data["status"], name, "{found}");
    assert!(data["next"].is_null(), "{found}");
    data
}

/// Exit 4 text: status, hub line, fix, retry and log on stdout, the
/// error line on stderr, no next command
async fn assert_setup_failure_text(url: &str, hub_log: &str) -> String {
    let output = opi_at(url, &["doctor"]).await;
    assert_eq!(code(&output), Some(NO_USABLE_PROBE), "{output:?}");
    let out = stdout(&output);
    assert!(
        line_from(&out, "OPI setup: ").len() > "OPI setup: ".len(),
        "{out}"
    );
    line_from(&out, "Hub: ");
    assert!(line_from(&out, "Fix: ").len() > "Fix: ".len(), "{out}");
    assert_eq!(line_from(&out, "Retry: "), RETRY, "{out}");
    assert!(
        line_from(&out, "Hub log: ").starts_with(&format!("Hub log: {hub_log}")),
        "{out}"
    );
    assert!(lines_from(&out, "Next: ").is_empty(), "{out}");
    assert!(!out.contains("opi target search"), "{out}");
    assert!(stderr(&output).contains("opi: error:"), "{output:?}");
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_available_probe_exits_0_ready_with_the_whole_document() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let hub_log = hub_log_of(&url).await;
    let (_, status) = json_run(&url, &["hub", "status"]).await;

    let (exit, found) = json_run(&url, &["doctor"]).await;
    assert_eq!(exit, Some(0), "{found}");
    assert_eq!(found["ok"], true, "{found}");
    let doctor = &found["result"];
    assert_document_members(doctor);
    assert_eq!(doctor["status"], "ready", "{found}");
    assert_eq!(
        doctor["hub"]["version"], status["result"]["hub_version"],
        "{found}"
    );
    assert_eq!(
        doctor["hub"]["api_version"], status["result"]["api_version"],
        "{found}"
    );
    // Reached by --hub: never started here, its paths are the hub machine's
    assert_eq!(doctor["hub"]["started"], false, "{found}");
    assert_eq!(doctor["hub"]["remote"], true, "{found}");
    assert_eq!(doctor["hub_log"]["path"], hub_log.as_str(), "{found}");
    assert_eq!(doctor["hub_log"]["on_hub_machine"], true, "{found}");
    assert!(doctor["hub_log"]["output_log"].is_null(), "{found}");
    let probes = doctor["probes"].as_array().unwrap();
    assert_eq!(probes.len(), 1, "{found}");
    assert_eq!(
        probes[0],
        json!({"selector": SCRIPTED_PROBE, "kind": "cmsis_dap", "serial": "SCRIPTED",
            "session_id": null, "attaching": false, "access": FREE}),
        "{found}"
    );
    assert_eq!(doctor["findings"][0]["kind"], "ok", "{found}");
    // The only probe needs no --probe
    assert_eq!(doctor["next"], "opi session attach", "{found}");

    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let out = stdout(&output);
    assert!(line_from(&out, "OPI setup: ").contains("ready"), "{out}");
    assert!(
        line_from(&out, "Hub: ").contains(status["result"]["hub_version"].as_str().unwrap()),
        "{out}"
    );
    assert!(
        line_from(&out, &format!("Probe: {SCRIPTED_PROBE}")).contains("ready"),
        "{out}"
    );
    let log_line = line_from(&out, "Hub log: ");
    assert!(
        log_line.starts_with(&format!("Hub log: {hub_log}")),
        "{out}"
    );
    assert!(log_line.contains("(on the hub's machine)"), "{out}");
    assert!(lines_from(&out, "Hub output log: ").is_empty(), "{out}");
    assert_eq!(
        line_from(&out, "Next: "),
        "Next: opi session attach",
        "{out}"
    );
    assert!(
        lines_from(&out, "Fix: ").is_empty() && lines_from(&out, "Retry: ").is_empty(),
        "{out}"
    );
    // Today's key line stays
    assert!(out.contains("hub key"), "{out}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hidden_hub_doctor_alias_gives_the_same_output_and_exit() {
    let ready = hub(&["success"]).await;
    let empty = discovering(ScriptedDiscoverySource::probes(Vec::new())).await;
    for (url, exit) in [(url_of(&ready), 0), (url_of(&empty), NO_USABLE_PROBE)] {
        for json in [true, false] {
            let words: &[&str] = if json { &["--json"] } else { &[] };
            let new = opi_at(&url, &[words, &["doctor"][..]].concat()).await;
            let alias = opi_at(&url, &[words, &["hub", "doctor"][..]].concat()).await;
            assert_eq!(code(&new), Some(exit), "{new:?}");
            assert_eq!(code(&alias), code(&new), "{alias:?}");
            assert_eq!(stdout(&alias), stdout(&new), "json {json}");
            assert_eq!(stderr(&alias), stderr(&new), "json {json}");
        }
    }
    // The alias itself carries the exit 4 document, not the old one
    let (exit, found) = json_run(&url_of(&empty), &["hub", "doctor"]).await;
    assert_setup_failure(exit, &found, "no_probe");
    ready.shutdown().await;
    empty.shutdown().await;
}

#[test]
fn help_names_opi_doctor_and_hides_hub_doctor() {
    let top = opi(&["--help"], &[]);
    let top = stdout(&top);
    assert!(
        top.lines()
            .any(|line| line.trim_start().starts_with("doctor ")),
        "{top}"
    );
    let hub = opi(&["hub", "--help"], &[]);
    let hub = stdout(&hub);
    assert!(
        !hub.lines()
            .any(|line| line.trim_start().starts_with("doctor")),
        "{hub}"
    );
    assert!(
        !top.contains("hub doctor") && !hub.contains("hub doctor"),
        "{top}\n{hub}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_only_probe_held_by_a_session_here_exits_0_and_names_the_session() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let session = unowned_session(&url, TARGET, None, true).await.to_string();

    let (exit, found) = json_run(&url, &["doctor"]).await;
    assert_eq!(exit, Some(0), "{found}");
    let probe = &found["result"]["probes"][0];
    assert_eq!(probe["session_id"], session.as_str(), "{found}");
    assert_eq!(probe["attaching"], false, "{found}");

    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let out = stdout(&output);
    assert!(
        line_from(&out, &format!("Probe: {SCRIPTED_PROBE}"))
            .ends_with(&format!("in use by session {session}")),
        "{out}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_probe_exits_4_no_probe_with_fix_setup_and_the_document() {
    let hub = discovering(ScriptedDiscoverySource::probes(Vec::new())).await;
    let url = url_of(&hub);
    let hub_log = hub_log_of(&url).await;

    let (exit, found) = json_run(&url, &["doctor"]).await;
    let data = assert_setup_failure(exit, &found, "no_probe");
    assert_eq!(data["probes"], json!([]), "{found}");
    assert_eq!(data["findings"][0]["kind"], "no_device", "{found}");
    assert_eq!(data["hub_log"]["path"], hub_log.as_str(), "{found}");

    assert_setup_failure_text(&url, &hub_log).await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_only_probe_denied_exits_4_with_the_hubs_kind() {
    let lone = record("lone", ConnectionState::PermissionDenied);
    let hub = discovering(ScriptedDiscoverySource::probes(vec![lone])).await;
    let url = url_of(&hub);
    let hub_log = hub_log_of(&url).await;

    let (exit, found) = json_run(&url, &["doctor"]).await;
    let data = assert_setup_failure(exit, &found, "permission");
    assert_eq!(data["probes"][0]["selector"], "lone", "{found}");
    assert_eq!(data["probes"][0]["access"], "denied", "{found}");
    assert_eq!(data["findings"][0]["kind"], "permission", "{found}");

    let out = assert_setup_failure_text(&url, &hub_log).await;
    assert!(
        line_from(&out, "Probe: lone").ends_with("permission denied"),
        "{out}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_failing_outright_exits_4_with_the_hub_doctor_kind() {
    for (failure, name) in [
        (DiscoveryFailure::Permission("usb".into()), "permission"),
        (DiscoveryFailure::Backend("libusb".into()), "driver"),
    ] {
        let hub = discovering(ScriptedDiscoverySource::failure(failure)).await;
        let url = url_of(&hub);
        let hub_log = hub_log_of(&url).await;

        let (exit, found) = json_run(&url, &["doctor"]).await;
        let data = assert_setup_failure(exit, &found, name);
        assert_eq!(data["probes"], json!([]), "{found}");
        assert_eq!(data["findings"][0]["kind"], name, "{found}");
        let listing = &data["probe_list_error"];
        assert!(
            listing["name"].is_string() && listing["message"].is_string(),
            "{found}"
        );

        assert_setup_failure_text(&url, &hub_log).await;
        hub.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_available_and_one_denied_probe_exit_0_and_print_both() {
    let hub = discovering(ScriptedDiscoverySource::probes(vec![
        record("good", ConnectionState::Available),
        record("denied", ConnectionState::PermissionDenied),
    ]))
    .await;
    let url = url_of(&hub);

    let (exit, found) = json_run(&url, &["doctor"]).await;
    assert_eq!(exit, Some(0), "{found}");
    assert_eq!(found["result"]["status"], "ready", "{found}");
    let access: Vec<(Value, Value)> = found["result"]["probes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|probe| (probe["selector"].clone(), probe["access"].clone()))
        .collect();
    assert_eq!(
        access,
        [
            (json!("good"), json!(FREE)),
            (json!("denied"), json!("denied"))
        ],
        "{found}"
    );
    assert!(found.get("error").is_none(), "{found}");
    // Two probes listed: attach without --probe would ask which, so Next names it
    assert_eq!(
        found["result"]["next"], "opi session attach --probe good",
        "{found}"
    );

    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let out = stdout(&output);
    assert!(line_from(&out, "Probe: good").contains("ready"), "{out}");
    assert!(
        line_from(&out, "Probe: denied").contains("permission"),
        "{out}"
    );
    assert_eq!(
        line_from(&out, "Next: "),
        "Next: opi session attach --probe good",
        "{out}"
    );
    // The way to a chip name follows Next directly
    let after_next = out
        .lines()
        .skip_while(|line| !line.starts_with("Next: "))
        .nth(1);
    assert_eq!(after_next, Some(IDENTIFY_LINE), "{out}");
    hub.shutdown().await;
}

/// Doctor text without the lines that only list probes and findings
fn advice_of(out: &str) -> String {
    out.lines()
        .filter(|line| !line.starts_with("Probe: ") && !line.starts_with("Finding: "))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_free_probes_are_both_named_as_ones_to_attach_and_a_denied_one_is_not() {
    let hub = discovering(ScriptedDiscoverySource::probes(vec![
        record("free-a", ConnectionState::Available),
        record("denied", ConnectionState::PermissionDenied),
        record("free-b", ConnectionState::Available),
    ]))
    .await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let advice = advice_of(&stdout(&output));
    assert_eq!(
        line_from(&advice, "Next: "),
        "Next: opi session attach --probe free-a",
        "{advice}"
    );
    assert_eq!(
        line_from(&advice, "  or: "),
        "  or: opi session attach --probe free-b",
        "{advice}"
    );
    assert!(!advice.contains("denied"), "{advice}");
    assert!(advice.contains("opi target search <part>"), "{advice}");

    let (exit, found) = json_run(&url, &["doctor"]).await;
    assert_eq!(exit, Some(0), "{found}");
    assert_eq!(
        found["result"]["next"], "opi session attach --probe free-a",
        "{found}"
    );
    hub.shutdown().await;
}

/// Stub hub answers for one doctor run: status, the listed probes and
/// the hub's finding; session.list has no session
fn stub_answers(
    session: Option<&str>,
    attaching: bool,
    access: &str,
    finding: &str,
) -> Vec<(&'static str, Value)> {
    vec![
        (
            "hub.status",
            json!({"result": {"api_version": RPC_API_VERSION, "hub_version": "0.0.0-stub", "pid": 1,
                "uptime_ms": 1, "endpoint": "wss://127.0.0.1:1", "discovery_path": "/stub-hub/hub.json",
                "log_dir": STUB_LOG_DIR}}),
        ),
        (
            "probe.list",
            json!({"result": {"probes": [{"selector": "stub-probe", "serial": "S1", "firmware_version": null,
                "capabilities": ["swd"], "kind": "cmsis_dap",
                "session_id": session, "attaching": attaching, "access": access}]}}),
        ),
        (
            "hub.doctor",
            json!({"result": {"findings": [{"kind": finding, "message": "stub advice"}]}}),
        ),
        ("session.list", json!({"result": {"sessions": []}})),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_in_use_with_no_session_yet_exits_0_as_attaching() {
    let answers = stub_answers(None, true, "allowed", "busy_device");
    let (url, _) = recording_hub(true, answers).await;

    let (exit, found) = json_run(&url, &["doctor"]).await;
    assert_eq!(exit, Some(0), "{found}");
    let probe = &found["result"]["probes"][0];
    assert!(probe["session_id"].is_null(), "{found}");
    assert_eq!(probe["attaching"], true, "{found}");

    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let out = stdout(&output);
    assert!(
        line_from(&out, "Probe: stub-probe").ends_with("in use in this hub (attaching)"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_free_probe_beside_one_in_use_is_named_in_the_only_attach_command() {
    let mut answers = stub_answers(None, true, "allowed", "ok");
    let probes = answers[1].1["result"]["probes"].as_array_mut().unwrap();
    let mut free = probes[0].clone();
    free["selector"] = json!("free");
    free["attaching"] = json!(false);
    probes.push(free);
    let (url, _) = recording_hub(true, answers).await;

    // Attach counts the probe in use too, so the command needs --probe
    let (exit, found) = json_run(&url, &["doctor"]).await;
    assert_eq!(exit, Some(0), "{found}");
    assert_eq!(
        found["result"]["next"], "opi session attach --probe free",
        "{found}"
    );

    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let out = stdout(&output);
    assert_eq!(
        line_from(&out, "Next: "),
        "Next: opi session attach --probe free",
        "{out}"
    );
    assert!(lines_from(&out, "  or: ").is_empty(), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_whose_session_is_not_listed_any_more_exits_0_as_closing() {
    let answers = stub_answers(Some(HOLDER), false, "allowed", "busy_device");
    let (url, _) = recording_hub(true, answers).await;

    let (exit, found) = json_run(&url, &["doctor"]).await;
    assert_eq!(exit, Some(0), "{found}");
    let probe = &found["result"]["probes"][0];
    assert_eq!(probe["session_id"], HOLDER, "{found}");
    assert_eq!(probe["attaching"], false, "{found}");

    let output = opi_at(&url, &["doctor"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let out = stdout(&output);
    assert!(
        line_from(&out, "Probe: stub-probe")
            .ends_with(&format!("in use in this hub (session {HOLDER} is closing)")),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_list_is_not_asked_for_a_free_probe() {
    let (url, seen) = recording_hub(true, stub_answers(None, false, "allowed", "ok")).await;
    let (exit, found) = json_run(&url, &["doctor"]).await;
    assert_eq!(exit, Some(0), "{found}");
    let asked = methods(&seen);
    for method in ["hub.status", "probe.list", "hub.doctor"] {
        assert!(
            asked.iter().any(|seen| seen == method),
            "{method}: {asked:?}"
        );
    }
    assert!(
        !asked.iter().any(|method| method == "session.list"),
        "{asked:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probe_list_decides_when_the_hub_finding_says_ok() {
    // Two discoveries raced: hub.doctor saw a usable probe, the list none
    for (access, name) in [("denied", "permission"), ("a_later_word", "driver")] {
        let (url, _) = recording_hub(true, stub_answers(None, false, access, "ok")).await;
        let (exit, found) = json_run(&url, &["doctor"]).await;
        let data = assert_setup_failure(exit, &found, name);
        assert_eq!(data["probes"][0]["access"], access, "{found}");
        let hub_log = Path::new(STUB_LOG_DIR).join(HUB_LOG_FILE);
        assert_eq!(
            data["hub_log"]["path"],
            hub_log.to_str().unwrap(),
            "{found}"
        );
    }
}

#[test]
fn with_no_hub_to_start_doctor_exits_3_with_its_name_and_the_report() {
    let output = opi(&["--json", "doctor"], &[]);
    assert_eq!(code(&output), Some(HUB_FAILURE), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "hub_program_not_found", "{error}");

    let output = opi(&["doctor"], &[]);
    assert_eq!(code(&output), Some(HUB_FAILURE), "{output:?}");
    let out = stdout(&output);
    line_from(&out, "OPI setup: ");
    assert_eq!(
        line_from(&out, "Fix: "),
        "Fix: fix the error below, then retry.",
        "{out}"
    );
    assert!(!out.contains("hub-output.log"), "{out}");
    assert_eq!(line_from(&out, "Retry: "), RETRY, "{out}");
    assert!(stderr(&output).contains("opi: error:"), "{output:?}");
}

#[test]
fn a_hub_doctor_starts_is_started_and_the_next_run_finds_it_running() {
    let install = Install::new(Hub::Real);
    let log_dir = hub_log_dir(&install.data);
    let hub_log = log_dir.join(HUB_LOG_FILE);
    let output_log = log_dir.join(HUB_OUTPUT_LOG);

    let output = install.opi(&["--json", "doctor"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let first = document(&output)["result"].clone();
    assert_document_members(&first);
    assert_eq!(first["hub"]["started"], true, "{first}");
    assert_eq!(first["hub"]["remote"], false, "{first}");
    assert_eq!(
        first["hub_log"]["path"],
        hub_log.to_str().unwrap(),
        "{first}"
    );
    assert_eq!(first["hub_log"]["on_hub_machine"], false, "{first}");
    if output_log.exists() {
        assert_eq!(
            first["hub_log"]["output_log"],
            output_log.to_str().unwrap(),
            "{first}"
        );
    }

    let output = install.opi(&["--json", "doctor"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let second = document(&output)["result"].clone();
    assert_eq!(second["hub"]["started"], false, "{second}");
    assert_eq!(
        second["hub_log"]["path"],
        hub_log.to_str().unwrap(),
        "{second}"
    );
    assert!(second["hub_log"]["output_log"].is_null(), "{second}");

    let output = install.opi(&["doctor"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let out = stdout(&output);
    let hub_line = line_from(&out, "Hub: ");
    assert!(
        hub_line.contains("already running") && !hub_line.contains("started"),
        "{out}"
    );
    assert_eq!(
        line_from(&out, "Hub log: "),
        format!("Hub log: {}", hub_log.display()),
        "{out}"
    );
    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));

    // Started again by doctor: the hub line says so
    let output = install.opi(&["doctor"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let out = stdout(&output);
    assert!(
        line_from(&out, "Hub: ").contains("started by this command"),
        "{out}"
    );
    assert_eq!(
        line_from(&out, "Hub log: "),
        format!("Hub log: {}", hub_log.display()),
        "{out}"
    );
    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
}
