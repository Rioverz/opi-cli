//! Probes opi-hub sees, opi-cli never opens a probe

use opi_client::Client;
use opi_protocol::{
    Lenient, ProbeAccess, ProbeIdentity, ProbeKind, ProbeList, ProbeListResult, ProbeVtref,
    ProbeVtrefParams,
};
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
        .call::<ProbeVtref>(ProbeVtrefParams {
            probe: selector.clone(),
        })
        .await
        .map_err(|error| Failure::client(&error))?;
    let probes = if result.target_voltage_mv.is_none() {
        // Failed listing only loses the reason
        client
            .call::<ProbeList>(())
            .await
            .map_or_else(|_| Vec::new(), |list| list.probes)
    } else {
        Vec::new()
    };
    let probe = probes.iter().find(|probe| probe.selector == selector);
    Ok(Rendered {
        json: Failure::encode(&result)?,
        human: vtref_text(result.target_voltage_mv, probe),
    })
}

/// Target voltage text in mV, else why the listed probe has no value
pub fn vtref_text(millivolts: Option<u64>, probe: Option<&ProbeIdentity>) -> String {
    if let Some(mv) = millivolts {
        return format!("target voltage: {mv} mV\n");
    }
    let reason = match probe {
        // Hub reads stlink and jlink only, held or not
        Some(probe) if !matches!(probe.kind, ProbeKind::Stlink | ProbeKind::Jlink) => {
            "not measured (this probe kind does not report it)"
        }
        Some(probe) if probe.session_id.is_some() || probe.attaching => {
            "not measured while a session holds this probe; it reads after `opi session detach`"
        }
        _ => "not measured (the read failed; the hub log says why)",
    };
    format!("target voltage: {reason}\n")
}

const HEADER: [&str; 4] = ["SELECTOR", "KIND", "SERIAL", "SESSION"];

pub(crate) fn human(list: &ProbeListResult, json: &Value) -> String {
    if list.probes.is_empty() {
        return "no probes\n".to_owned();
    }
    // Kind as opi-hub text, unknown values included
    let rows: Vec<[String; 4]> = list
        .probes
        .iter()
        .zip(json["probes"].as_array().into_iter().flatten())
        .map(|(probe, encoded)| {
            [
                probe.selector.clone(),
                text(&encoded["kind"]),
                probe.serial.clone().unwrap_or_else(|| "-".to_owned()),
                holder(probe),
            ]
        })
        .collect();
    let mut table = text_table(HEADER, rows);
    for probe in &list.probes {
        if probe.access == Lenient::Known(ProbeAccess::Denied) {
            table.push_str(&probe.selector);
            table.push_str(": no access: see opi doctor\n");
        }
    }
    table
}

/// Session cell of a probe: the session id, attaching, or - for none
fn holder(probe: &ProbeIdentity) -> String {
    match probe.session_id {
        Some(session) => session.to_string(),
        None if probe.attaching => "attaching".to_owned(),
        None => "-".to_owned(),
    }
}
