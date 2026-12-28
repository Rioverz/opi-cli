//! Print GDB connect line for a probe session, never starts GDB

use opi_client::{Client, Session};
use opi_protocol::{ControlOwner, HubStatus, SessionId, SessionList, SessionStatus};

use crate::commands::GdbArgs;
use crate::confirm::Confirm;
use crate::control;
use crate::exit_codes::Exit;
use crate::lease::note;
use crate::output::{Failure, OwnName, Rendered};
use crate::remember::Picking;
use crate::session::{attach_hint, probe_selector, selector_of};
use crate::{Environment, client_id};

/// GDB Request
struct Asked<'a> {
    session: Option<SessionId>,
    probe: Option<&'a str>,
    /// Client name, label for next GDB to enter
    name: &'a str,
    /// Force reason when forcing
    force: Option<&'a str>,
    confirm: Confirm,
    picking: &'a Picking,
}

/// Run gdb command, name is global name flag
pub async fn command(
    client: &Client,
    args: &GdbArgs,
    name: Option<&str>,
    environment: &Environment,
    picking: &Picking,
) -> Result<Rendered, Failure> {
    let name = client_id(name, environment);
    let asked = Asked {
        session: args.session,
        probe: args.probe.as_deref(),
        name: &name,
        force: args.reason.as_deref(),
        confirm: Confirm {
            yes: args.yes,
            interactive: environment.interactive,
        },
        picking,
    };
    run(client, &asked).await
}

async fn run(client: &Client, asked: &Asked<'_>) -> Result<Rendered, Failure> {
    // Join open session on probe and tell user
    let (selector, open) = if let Some(id) = asked.session {
        (selector_of(client, id).await?, Some(id))
    } else {
        let selector = probe_selector(client, asked.probe, asked.picking).await?;
        let open = client
            .call::<SessionList>(())
            .await
            .map_err(|error| Failure::client(&error))?
            .sessions
            .into_iter()
            .find(|status| {
                status
                    .probe
                    .as_ref()
                    .is_some_and(|probe| probe.selector == selector)
            })
            .map(|status| status.session_id);
        (selector, open)
    };
    let (session, _) = client
        .attach_to_watch(&selector, None, None, None)
        .await
        .map_err(|error| {
            let mut failure = Failure::changing(&error);
            // Way back to opi gdb after the hint
            if let Some(hint) = attach_hint(None, &error) {
                failure.message = format!("{}{hint}", failure.message.trim_end_matches('.'));
                failure.message.push_str(", then run `opi gdb` again");
            }
            failure
        })?;
    if let Some(open) = open {
        note(&format!("joined open session {open}"));
    }
    // Label next GDB with client name
    session
        .gdb_info(Some(asked.name))
        .await
        .map_err(|error| Failure::client(&error))?;
    let mut status = read_status(&session).await?;
    if let Some(holder) = status.controller.clone() {
        match asked.force {
            // GDB would be refused, address in JSON only
            None => return Err(controlled(&status, &holder, "use --force --reason")?),
            Some(reason) => {
                let forced =
                    control::take_and_release(&session, &holder, reason, asked.confirm).await?;
                // GDB commands wait on the command the force left running
                if let Some(running) = &forced.in_flight {
                    note(&control::running_text(running));
                }
                status = read_status(&session).await?;
                // Still held after failed release or race, print no address
                if let Some(holder) = status.controller.clone() {
                    return Err(controlled(&status, &holder, "held again after --force")?);
                }
            }
        }
    }
    // Attach binds door, failed bind leaves none
    let Some(address) = status.gdb_address.clone() else {
        return Err(no_door(client, &status).await?);
    };
    // Note system-chosen port on stderr so stdout stays one line
    if status.gdb_port_fallback {
        note(&format!(
            "GDB door on {address}, not this probe's fixed port (fallback)"
        ));
    }
    Ok(Rendered {
        json: Failure::encode(&status)?,
        human: format!("target extended-remote {address}\n"),
    })
}

async fn read_status(session: &Session<'_>) -> Result<SessionStatus, Failure> {
    session
        .status()
        .await
        .map_err(|error| Failure::client(&error))
}

/// Session controlled failure, exit 6 with status in data
fn controlled(
    status: &SessionStatus,
    holder: &ControlOwner,
    why: &str,
) -> Result<Failure, Failure> {
    let mut failure = Failure::own(
        Exit::Control,
        OwnName::SessionControlled,
        format!(
            "session {} is controlled by {}; GDB would be refused ({why})",
            status.session_id,
            control::holder_text(holder)
        ),
    );
    failure.add_data("status", Failure::encode(status)?);
    Ok(failure)
}

/// No door failure, exit 5 naming opi-hub log
async fn no_door(client: &Client, status: &SessionStatus) -> Result<Failure, Failure> {
    let logs = match client.call::<HubStatus>(()).await {
        Ok(hub) => format!("opi-hub's log in {} says why", hub.log_dir),
        Err(_) => "opi-hub's log says why".to_owned(),
    };
    let mut failure = Failure::own(
        Exit::State,
        OwnName::NoGdbDoor,
        format!("session {} has no GDB door; {logs}", status.session_id),
    );
    failure.add_data("status", Failure::encode(status)?);
    Ok(failure)
}
