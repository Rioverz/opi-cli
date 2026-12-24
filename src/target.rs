//! opi-hub target catalog and probe target, reads only

use opi_client::Client;
use opi_protocol::{
    TargetCatalogEntry, TargetList, TargetResolve, TargetResolveParams, TargetSearch,
    TargetSearchParams,
};

use crate::commands::TransportArg;
use crate::output::{Failure, Rendered, encoded_text, text, text_table};
use crate::remember::Picking;
use crate::session::{attach_hint, probe_selector, wire_transport};

/// List catalog, one row per entry
pub async fn list(client: &Client) -> Result<Rendered, Failure> {
    let result = client
        .call::<TargetList>(())
        .await
        .map_err(|error| Failure::client(&error))?;
    Ok(Rendered {
        json: Failure::encode(&result)?,
        human: table(&result.targets),
    })
}

/// Search catalog by text
pub async fn search(client: &Client, text: &str) -> Result<Rendered, Failure> {
    let result = client
        .call::<TargetSearch>(TargetSearchParams {
            query: text.to_owned(),
        })
        .await
        .map_err(|error| Failure::client(&error))?;
    Ok(Rendered {
        json: Failure::encode(&result)?,
        human: table(&result.targets),
    })
}

/// Resolve target on chosen probe
pub async fn resolve(
    client: &Client,
    probe: Option<&str>,
    transport: Option<TransportArg>,
    picking: &Picking,
) -> Result<Rendered, Failure> {
    let selector = probe_selector(client, probe, picking).await?;
    let identity = client
        .call::<TargetResolve>(TargetResolveParams {
            probe: selector.clone(),
            transport: wire_transport(transport),
        })
        .await
        .map_err(|error| {
            let mut failure = Failure::client(&error);
            if let Some(hint) = attach_hint(None, &error) {
                // The hub's message may end in a full stop
                failure.message = format!("{}{hint}", failure.message.trim_end_matches('.'));
            }
            failure
        })?;
    let json = Failure::encode(&identity)?;
    Ok(Rendered {
        human: format!(
            "{selector}: {} over {}\n",
            identity.probe_rs_target,
            text(&json["transport"])
        ),
        json,
    })
}

const HEADER: [&str; 3] = ["TARGET", "FAMILY", "PROVENANCE"];

pub(crate) fn table(targets: &[TargetCatalogEntry]) -> String {
    if targets.is_empty() {
        return "no targets\n".to_owned();
    }
    let rows: Vec<[String; 3]> = targets
        .iter()
        .map(|entry| {
            [
                entry.target.clone(),
                entry.family.clone(),
                encoded_text(&entry.provenance),
            ]
        })
        .collect();
    text_table(HEADER, rows)
}
