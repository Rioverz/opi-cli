//! Force control of a session, then release it at once

use opi_client::{Client, ClientError, Session};
use opi_protocol::{
    ControlOwner, ErrorCode, ForceApproval, InFlightOperation, Lenient, OwnerKind, SessionId,
};
use serde_json::{Value, json};

use crate::commands::ControlVerb;
use crate::confirm::{Confirm, Decision};
use crate::lease::note;
use crate::output::{Failure, Rendered};
use crate::session::{client_name, pick_listed};

// Stderr note after an InvalidParams refusal of an unattended force
const UNATTENDED_HINT: &str = "--yes sent the force as unattended; drop --yes to be asked instead";

pub async fn run(
    client: &Client,
    verb: &ControlVerb,
    interactive: bool,
) -> Result<Rendered, Failure> {
    match verb {
        ControlVerb::Force {
            reason,
            session,
            yes,
        } => {
            let confirm = Confirm {
                yes: *yes,
                interactive,
            };
            force(client, session.session, reason, confirm).await
        }
    }
}

async fn force(
    client: &Client,
    flag: Option<SessionId>,
    reason: &str,
    confirm: Confirm,
) -> Result<Rendered, Failure> {
    let id = pick_listed(client, flag).await?;
    let session = client.session(id);
    let status = session
        .status()
        .await
        .map_err(|error| Failure::client(&error))?;
    let Some(holder) = status.controller else {
        return Ok(Rendered {
            json: json!({
                "session_id": id,
                "forced": false,
                "previous_controller": null,
                "in_flight": null,
            }),
            human: format!("no one holds control of session {id}; nothing forced\n"),
        });
    };
    let who = holder_text(&holder);
    let forced = take_and_release(&session, &holder, reason, confirm).await?;
    let mut human = if forced.released {
        format!("took control of session {id} from {who} and released it\n")
    } else {
        format!("took control of session {id} from {who}; release failed, see stderr\n")
    };
    if let Some(running) = &forced.in_flight {
        human.push_str(&running_text(running));
        human.push('\n');
    }
    Ok(Rendered {
        json: json!({
            "session_id": id,
            "forced": true,
            "released": forced.released,
            "previous_controller": Failure::encode(&holder)?,
            "in_flight": Failure::encode(&forced.in_flight)?,
        }),
        human,
    })
}

/// Approval the force sends: interactive only when a person was asked
///
///   asked: the y/N question was shown and answered yes
pub(crate) fn force_approval(asked: bool) -> ForceApproval {
    if asked {
        ForceApproval::Interactive
    } else {
        ForceApproval::Unattended
    }
}

/// What a force did: release result and the command it left running
pub(crate) struct Forced {
    pub released: bool,
    pub in_flight: Option<InFlightOperation>,
}

/// Ask, take control from holder, release at once
///
///   return: release done, else a stderr note and a held session
///   and the command the worker ran at the seize
pub(crate) async fn take_and_release(
    session: &Session<'_>,
    holder: &ControlOwner,
    reason: &str,
    confirm: Confirm,
) -> Result<Forced, Failure> {
    let id = session.id();
    confirm
        .ask(
            &format!("session {id} is controlled by {}", holder_text(holder)),
            "Take control from them? [y/N] ",
        )
        .await?;
    let approval = force_approval(confirm.decision() == Decision::Ask);
    // Send reason as typed, opi-hub trims and checks it
    let taken = session
        .force_control(approval, reason)
        .await
        .map_err(|error| {
            if approval == ForceApproval::Unattended
                && matches!(
                    error,
                    ClientError::Hub {
                        code: ErrorCode::InvalidParams,
                        ..
                    }
                )
            {
                note(UNATTENDED_HINT);
            }
            Failure::changing(&error)
        })?;
    let released = match session.release_control().await {
        Ok(_) => true,
        Err(error) => {
            note(&format!(
                "control of session {id} was not released: {error}"
            ));
            false
        }
    };
    Ok(Forced {
        released,
        in_flight: taken.in_flight,
    })
}

/// Holder name with kind when known, as alice (rpc)
pub fn holder_text(owner: &ControlOwner) -> String {
    named(
        owner.connection_id,
        owner.client_id.as_deref(),
        owner.kind.as_ref(),
    )
}

/// Connection name with kind when known, as alice (rpc)
fn named(connection_id: u64, client_id: Option<&str>, kind: Option<&Lenient<OwnerKind>>) -> String {
    let name = client_name(connection_id, client_id);
    match kind.map(serde_json::to_value) {
        Some(Ok(Value::String(kind))) => format!("{name} ({kind})"),
        Some(Ok(other)) => format!("{name} ({other})"),
        _ => name,
    }
}

/// Line naming the command a force left running
pub(crate) fn running_text(running: &InFlightOperation) -> String {
    let kind = match &running.kind {
        Lenient::Known(method) => method.name(),
        Lenient::Unknown(word) => word,
    };
    let from = running.origin.as_ref().map_or_else(String::new, |origin| {
        let who = named(
            origin.connection_id,
            origin.client_id.as_deref(),
            origin.kind.as_ref(),
        );
        format!(" from {who}")
    });
    format!(
        "{kind} (operation {}){from} is still running; its result comes as a session.operation event",
        running.operation_id
    )
}
