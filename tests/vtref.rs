//! Probe vtref on in-process opi-hub with scripted discovery source

mod common;

use common::document;
use common::hub::{
    TARGET, catalog, client, code, hub, methods, opi_at, pin, recording_hub, scripted_worker,
    serve, stdout, url_of, worker_config,
};
use opi_hub::{ConnectionState, ProbeRecord, RpcState, ScriptedDiscoverySource};
use serde_json::{Value, json};

/// Probe selectors and serial, a jlink probe the scripted source measures
const MEASURED: &str = "scripted-probe";
const MEASURED_SERIAL: &str = "SCRIPTED";
const GENERIC: &str = "generic";

/// Text of a probe kind with no voltage read
const NO_READ_KIND: &str = "target voltage: not measured (this probe kind does not report it)\n";
/// Text of a probe held by a session
const HELD: &str = "target voltage: not measured while a session holds this probe; \
                    it reads after `opi session detach`\n";
/// Text of a failed voltage read
const READ_FAILED: &str = "target voltage: not measured (the read failed; the hub log says why)\n";
/// Session id a scripted answer gives as the holder
const HOLDER: &str = "sess-00000000000000000000000000000007";

fn record(selector: &str, serial: &str, capabilities: &[&str]) -> ProbeRecord {
    ProbeRecord {
        selector: selector.into(),
        serial: Some(serial.into()),
        firmware: None,
        capabilities: capabilities.iter().map(|&word| word.into()).collect(),
        connection_state: ConnectionState::Available,
    }
}

/// opi-hub with a jlink probe at 3304 mV, a generic probe and its source
async fn measuring_hub() -> (opi_hub::HubServerTask, ScriptedDiscoverySource) {
    let source = ScriptedDiscoverySource::probes(vec![
        record(MEASURED, MEASURED_SERIAL, &["swd", "jlink"]),
        record(GENERIC, "G", &["cmsis-dap"]),
    ])
    .with_voltage(Ok(Some(3304)));
    let state = RpcState::with_discovery(
        worker_config(scripted_worker(), &["success"]),
        catalog(),
        Box::new(source.clone()),
    );
    (serve(state).await, source)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scripted_probe_is_not_measured_and_exits_0() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);

    let output = opi_at(&url, &["probe", "vtref"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), NO_READ_KIND);

    let output = opi_at(&url, &["--json", "probe", "vtref"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let found = document(&output);
    assert!(
        found["result"]
            .as_object()
            .unwrap()
            .get("target_voltage_mv")
            .is_some_and(serde_json::Value::is_null),
        "{found}"
    );
    pin("probe-vtref-not-measured", found);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_measuring_probe_prints_its_millivolts_and_two_probes_need_probe() {
    let (hub, source) = measuring_hub().await;
    let url = url_of(&hub);

    // Two probes and no probe flag, no guess
    let output = opi_at(&url, &["--json", "probe", "vtref"]).await;
    assert_eq!(code(&output), Some(2), "{output:?}");
    let refused = document(&output);
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(MEASURED) && message.contains(GENERIC),
        "{refused}"
    );

    // Probe by serial picks the jlink probe
    let output = opi_at(&url, &["probe", "vtref", "--probe", MEASURED_SERIAL]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "target voltage: 3304 mV\n");
    let output = opi_at(&url, &["--json", "probe", "vtref", "--probe", MEASURED]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let found = document(&output);
    assert_eq!(found["result"]["target_voltage_mv"], 3304, "{found}");
    pin("probe-vtref-measured", found);

    // Probe by selector picks generic probe with no measurement
    let output = opi_at(&url, &["probe", "vtref", "--probe", GENERIC]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), NO_READ_KIND);
    // One read per measured call, none for the refusal or generic probe
    assert_eq!(source.voltage_calls(), 2);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_in_an_open_session_reports_no_value_and_takes_no_read() {
    let (hub, source) = measuring_hub().await;
    let url = url_of(&hub);
    let holder = client(&url, "holder").await;
    holder
        .attach(MEASURED, Some(TARGET), None, true, None)
        .await
        .unwrap();

    let output = opi_at(
        &url,
        &["--json", "probe", "vtref", "--probe", MEASURED_SERIAL],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(
        document(&output)["result"]["target_voltage_mv"].is_null(),
        "{output:?}"
    );
    let output = opi_at(&url, &["probe", "vtref", "--probe", MEASURED_SERIAL]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(stdout(&output), HELD);
    // Source has a voltage set, so the hold is the only reason for none
    assert_eq!(source.voltage_calls(), 0);
    holder.close().await;
    hub.shutdown().await;
}

/// probe.list answer with one probe of this kind and holder
fn listed(kind: &str, session: Option<&str>, attaching: bool) -> Value {
    json!({"result": {"probes": [{
        "selector": MEASURED, "serial": MEASURED_SERIAL,
        "firmware_version": null,
        "capabilities": [], "kind": kind,
        "session_id": session, "attaching": attaching, "access": "allowed"}]}})
}

/// probe.vtref answer with no value
fn no_voltage() -> Value {
    json!({"result": {"target_voltage_mv": null}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_voltage_says_the_kind_the_hold_or_the_failed_read() {
    for (kind, session, attaching, text) in [
        ("cmsis_dap", None, false, NO_READ_KIND),
        ("cmsis_dap", Some(HOLDER), false, NO_READ_KIND),
        ("a_later_kind", None, false, NO_READ_KIND),
        ("stlink", Some(HOLDER), false, HELD),
        ("jlink", Some(HOLDER), false, HELD),
        // Held for an attach, no session yet
        ("stlink", None, true, HELD),
        ("stlink", None, false, READ_FAILED),
        ("jlink", None, false, READ_FAILED),
    ] {
        let case = format!("{kind} {session:?} attaching {attaching}");
        let answers = vec![
            ("probe.list", listed(kind, session, attaching)),
            ("probe.vtref", no_voltage()),
        ];
        let (url, seen) = recording_hub(true, answers).await;
        let output = opi_at(&url, &["probe", "vtref"]).await;
        assert_eq!(code(&output), Some(0), "{case}: {output:?}");
        assert_eq!(stdout(&output), text, "{case}");
        assert!(
            methods(&seen).iter().any(|method| method == "probe.vtref"),
            "{case}: the hub is asked first"
        );

        let output = opi_at(&url, &["--json", "probe", "vtref"]).await;
        assert_eq!(
            document(&output)["result"],
            json!({"target_voltage_mv": null}),
            "{case}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_gone_or_a_failed_list_after_the_voltage_read_gives_the_failed_read_text() {
    for second in [
        json!({"result": {"probes": []}}),
        json!({"error": {"code": -32603, "message": "probe list failed"}}),
    ] {
        let answers = vec![
            ("probe.list", listed("stlink", None, false)),
            ("probe.list", second.clone()),
            ("probe.vtref", no_voltage()),
        ];
        let (url, _seen) = recording_hub(true, answers).await;
        let output = opi_at(&url, &["probe", "vtref"]).await;
        assert_eq!(code(&output), Some(0), "{second}: {output:?}");
        assert_eq!(stdout(&output), READ_FAILED, "{second}");
    }
}
