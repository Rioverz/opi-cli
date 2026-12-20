//! Probe vtref on in-process opi-hub with scripted discovery source

mod common;

use common::document;
use common::hub::{
    TARGET, catalog, client, code, hub, opi_at, pin, scripted_worker, serve, stdout, url_of,
    worker_config,
};
use opi_hub::{ConnectionState, ProbeRecord, RpcState, ScriptedDiscoverySource};

/// Probe selectors and serial, a jlink probe the scripted source measures
const MEASURED: &str = "scripted-probe";
const MEASURED_SERIAL: &str = "SCRIPTED";
const GENERIC: &str = "generic";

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
    assert_eq!(
        stdout(&output),
        "target voltage: not measured (this probe does not report it)\n"
    );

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
    assert_eq!(
        stdout(&output),
        "target voltage: not measured (this probe does not report it)\n"
    );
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
    // Source has a voltage set, so the hold is the only reason for none
    assert_eq!(source.voltage_calls(), 0);
    holder.close().await;
    hub.shutdown().await;
}
