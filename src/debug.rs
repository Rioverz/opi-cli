//! Core run control, changing calls go through lease

use std::time::Duration;

use opi_client::{Client, Event, Session};
use opi_protocol::{Ack, RunState, SessionId, SessionStatus};
use serde_json::{Value, json};

use crate::commands::DebugVerb;
use crate::exit_codes::Exit;
use crate::lease;
use crate::output::{Failure, OwnName, Rendered, text};
use crate::session::{pick, pick_listed};

/// Leased Run Control Calls
#[derive(Debug, Clone, Copy)]
enum Call {
    Halt,
    Run,
    Step,
    Reset,
    ResetHalt,
}

impl Call {
    fn name(self) -> &'static str {
        match self {
            Self::Halt => "halt",
            Self::Run => "run",
            Self::Step => "step",
            Self::Reset => "reset",
            Self::ResetHalt => "reset-halt",
        }
    }
}

/// Run debug command
pub async fn run(client: &Client, verb: &DebugVerb) -> Result<Rendered, Failure> {
    let (call, session, timeout_ms) = match verb {
        DebugVerb::Halt { session, timeout } => (Call::Halt, session, timeout.timeout_ms),
        DebugVerb::Run { session } => (Call::Run, session, None),
        DebugVerb::Step { session } => (Call::Step, session, None),
        DebugVerb::Reset { session } => (Call::Reset, session, None),
        DebugVerb::ResetHalt { session, timeout } => (Call::ResetHalt, session, timeout.timeout_ms),
        DebugVerb::StopReason { session } => return stop_reason(client, session.session).await,
        DebugVerb::WaitHalted { session, timeout } => {
            return wait_halted(client, session.session, timeout.timeout_ms).await;
        }
    };
    let id = pick(client, session.session).await?;
    // opi-hub caps timeout, larger one refused with exit 2
    let leased = lease::with_control(client, id, async |session: &Session<'_>| match call {
        Call::Halt => session.halt(timeout_ms).await,
        Call::Run => session.run().await,
        Call::Step => session.step().await,
        Call::Reset => session.reset().await,
        Call::ResetHalt => session.reset_halt(timeout_ms).await,
    })
    .await?;
    if let Some(failure) = &leased.release_failure {
        lease::note(failure);
    }
    done(client, id, call.name(), &leased.result).await
}

/// Ack and run state after, ack decides exit, failed read is a note
async fn done(client: &Client, id: SessionId, name: &str, ack: &Ack) -> Result<Rendered, Failure> {
    let status = match client.session(id).status().await {
        Ok(status) => Some(status),
        Err(error) => {
            lease::note(&format!(
                "the run state of session {id} after the {name} could not be read: {error}"
            ));
            None
        }
    };
    let (run_state, stop_reason) = state(status.as_ref())?;
    let human = match &status {
        Some(_) => format!(
            "{name}: done (operation {}); session {id} is {}{}\n",
            ack.operation_id,
            text(&run_state),
            reason_text(&stop_reason)
        ),
        None => format!("{name}: done (operation {})\n", ack.operation_id),
    };
    Ok(Rendered {
        json: json!({
            "ack": Failure::encode(ack)?,
            "run_state": run_state,
            "stop_reason": stop_reason,
        }),
        human,
    })
}

/// Run state and last stop reason, none while running
async fn stop_reason(client: &Client, flag: Option<SessionId>) -> Result<Rendered, Failure> {
    let id = pick_listed(client, flag).await?;
    let status = client
        .session(id)
        .status()
        .await
        .map_err(|error| Failure::client(&error))?;
    status_rendered(id, &status)
}

/// Session, run state and stop reason, as stop-reason prints them
fn status_rendered(id: SessionId, status: &SessionStatus) -> Result<Rendered, Failure> {
    let (run_state, stop_reason) = state(Some(status))?;
    Ok(Rendered {
        human: format!(
            "session {id} is {}{}\n",
            text(&run_state),
            reason_text(&stop_reason)
        ),
        json: json!({
            "session_id": id.to_string(),
            "run_state": run_state,
            "stop_reason": stop_reason,
        }),
    })
}

/// Wait for the core to halt, reads only, the target is never changed
async fn wait_halted(
    client: &Client,
    flag: Option<SessionId>,
    timeout_ms: u32,
) -> Result<Rendered, Failure> {
    let id = pick(client, flag).await?;
    let bound = Duration::from_millis(u64::from(timeout_ms));
    let status = tokio::time::timeout(bound, halt_wait(client, id))
        .await
        .map_err(|_| {
            Failure::own(
                Exit::Timeout,
                OwnName::Timeout,
                format!(
                    "session {id} did not halt within {timeout_ms} ms; the target was not changed"
                ),
            )
        })??;
    if halt_wait_step(&status) == Waited::Stopped {
        let (run_state, stop_reason) = state(Some(&status))?;
        let mut failure = Failure::own(
            Exit::State,
            OwnName::NotHalted,
            format!("session {id} is {}, not halted", text(&run_state)),
        );
        failure.data = Some(json!({
            "run_state": run_state,
            "stop_reason": stop_reason,
        }));
        return Err(failure);
    }
    status_rendered(id, &status)
}

/// Status that ends the wait, halted or stopped another way
///
/// Subscribe comes before the status read, so a halt between them is
/// still seen as an event
async fn halt_wait(client: &Client, id: SessionId) -> Result<SessionStatus, Failure> {
    loop {
        let (_, mut events) = client
            .subscribe()
            .await
            .map_err(|error| Failure::client(&error))?;
        let status = client
            .session(id)
            .status()
            .await
            .map_err(|error| Failure::client(&error))?;
        if halt_wait_step(&status) != Waited::Wait {
            return Ok(status);
        }
        loop {
            let Some(event) = events.next().await else {
                return Err(wait_closed("the connection to opi-hub closed"));
            };
            match event {
                Event::StateChanged(changed)
                    if changed.session_id == id
                        && halt_wait_step(&changed.status) != Waited::Wait =>
                {
                    return Ok(changed.status);
                }
                // Stream ended, a new subscribe and read see a missed halt
                Event::Overflowed(_) | Event::ClientOverflowed { .. } => break,
                Event::HubStopping(stopping) => {
                    return Err(wait_closed(&format!(
                        "opi-hub is stopping: {}",
                        stopping.stop
                    )));
                }
                _ => {}
            }
        }
    }
}

fn wait_closed(cause: &str) -> Failure {
    Failure::own(
        Exit::Hub,
        OwnName::ConnectionClosed,
        format!("the halt wait stopped: {cause}"),
    )
}

/// What one status means for the halt wait
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waited {
    Done,
    Wait,
    Stopped,
}

fn halt_wait_step(status: &SessionStatus) -> Waited {
    match status.run_state {
        RunState::Halted => Waited::Done,
        RunState::Running | RunState::Recovering | RunState::NotRead => Waited::Wait,
        RunState::Detached | RunState::LockedUp | RunState::Unknown(_) => Waited::Stopped,
    }
}

/// Run state and stop reason as sent, null without status
fn state(status: Option<&SessionStatus>) -> Result<(Value, Value), Failure> {
    let Some(status) = status else {
        return Ok((Value::Null, Value::Null));
    };
    Ok((
        Failure::encode(&status.run_state)?,
        Failure::encode(&status.stop_reason)?,
    ))
}

fn reason_text(stop_reason: &Value) -> String {
    if stop_reason.is_null() {
        String::new()
    } else {
        format!(", stopped by {}", text(stop_reason))
    }
}

#[cfg(test)]
mod tests;
