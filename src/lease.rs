//! Control lease of changing calls, acquire, call, release, no seize

use std::io::Write;

use opi_client::{Client, ClientError, Session};
use opi_protocol::{Ack, ControlOwner, SessionId};

use crate::output::{Failure, Rendered};
use crate::session::owner_name;

/// Call result and release failure, lease also ends with connection
#[derive(Debug)]
pub struct Leased<T> {
    pub result: T,
    pub release_failure: Option<String>,
}

/// Acquire session control, refusal names controller and held exits 6
pub async fn acquire(session: &Session<'_>, not_done: &str) -> Result<(), Failure> {
    acquire_owner(session, not_done).await.map(drop)
}

/// Acquire session control and its owner, refusal as acquire
pub(crate) async fn acquire_owner(
    session: &Session<'_>,
    not_done: &str,
) -> Result<ControlOwner, Failure> {
    let error = match session.acquire_control().await {
        Ok(owner) => return Ok(owner),
        Err(error) => error,
    };
    let mut failure = Failure::client(&error);
    if failure.code.is_some()
        && let Ok(status) = session.status().await
        && let Some(owner) = &status.controller
    {
        failure.message = format!(
            "session {} is controlled by {}; {not_done} ({})",
            session.id(),
            owner_name(owner),
            failure.message
        );
        // Add controller to opi-hub data, keep its members
        failure.add_data("controller", Failure::encode(owner)?);
    }
    Err(failure)
}

/// Acquire, run call, always release, lost connection exits 9
pub async fn with_control<T>(
    client: &Client,
    id: SessionId,
    call: impl AsyncFnOnce(&Session<'_>) -> Result<T, ClientError>,
) -> Result<Leased<T>, Failure> {
    let session = client.session(id);
    acquire(&session, "nothing was changed").await?;
    let outcome = call(&session).await;
    let release_failure = release(&session).await;
    match outcome {
        Ok(result) => Ok(Leased {
            result,
            release_failure,
        }),
        Err(error) => Err(Failure::changing(&error)),
    }
}

/// Release control, failure as note text
pub(crate) async fn release(session: &Session<'_>) -> Option<String> {
    session.release_control().await.err().map(|error| {
        format!(
            "control of session {} was not released: {error}",
            session.id()
        )
    })
}

/// Prefix of every note line
pub(crate) const NOTE_PREFIX: &str = "opi: note: ";

/// Note line on stderr, exit unchanged
pub fn note(line: &str) {
    // Ignore closed stderr
    writeln!(std::io::stderr(), "{NOTE_PREFIX}{line}").ok();
}

/// Render acknowledged change with failed release as note
pub fn acked(what: &str, leased: &Leased<Ack>) -> Result<Rendered, Failure> {
    if let Some(failure) = &leased.release_failure {
        note(failure);
    }
    Ok(Rendered {
        json: Failure::encode(&leased.result)?,
        human: format!("{what}: done (operation {})\n", leased.result.operation_id),
    })
}
