//! Probes opi-hub sees, opi-cli never opens a probe

use opi_client::Client;
use opi_protocol::{ProbeList, ProbeListResult, ProbeVtref, ProbeVtrefParams};
use serde_json::Value;

use crate::output::{Failure, Rendered, text, text_table};
use crate::remember::Picking;
use crate::session::probe_selector;

pub async fn list(client: &Client) -> Result<Rendered, Failure> {
    let list = client
        .call::<ProbeList>(())
        .await
        .map_err(|error| Failure::client(&error))?;
    let json = Failure::encode(&list)?;
    Ok(Rendered {
        human: human(&list, &json),
        json,
    })
}

/// Read probe target voltage
///
/// jlink and stlink probes report no value while a session holds it
pub async fn vtref(
    client: &Client,
    probe: Option<&str>,
    picking: &Picking,
) -> Result<Rendered, Failure> {
    let selector = probe_selector(client, probe, picking).await?;
    let result = client
        .call::<ProbeVtref>(ProbeVtrefParams { probe: selector })
        .await
        .map_err(|error| Failure::client(&error))?;
    Ok(Rendered {
        json: Failure::encode(&result)?,
        human: vtref_text(result.target_voltage_mv),
    })
}

/// Target voltage text in mV, no value means not measured
pub fn vtref_text(millivolts: Option<u64>) -> String {
    match millivolts {
        Some(mv) => format!(
            "target voltage: {mv} mV
"
        ),
        None => "target voltage: not measured (this probe does not report it)
"
        .to_owned(),
    }
}

const HEADER: [&str; 5] = ["SELECTOR", "KIND", "SERIAL", "STATE", "VTREF"];

pub(crate) fn human(list: &ProbeListResult, json: &Value) -> String {
    if list.probes.is_empty() {
        return "no probes\n".to_owned();
    }
    // Kind and state as opi-hub text, unknown values included
    let rows: Vec<[String; 5]> = list
        .probes
        .iter()
        .zip(json["probes"].as_array().into_iter().flatten())
        .map(|(probe, encoded)| {
            [
                probe.selector.clone(),
                text(&encoded["kind"]),
                probe.serial.clone().unwrap_or_else(|| "-".to_owned()),
                text(&encoded["connection_state"]),
                probe
                    .target_voltage_mv
                    .map_or_else(|| "-".to_owned(), |mv| format!("{mv} mV")),
            ]
        })
        .collect();
    text_table(HEADER, rows)
}
