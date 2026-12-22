//! Flash program and erase, events in order before result

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use opi_client::{Client, ClientError, Event, Events, Options, Session, error_reading};
use opi_protocol::{
    EraseToken, ErrorCode, FlashOutcome, FlashRegion, FlashResult, ImageFormat, Lenient,
    MAX_REQUEST_MESSAGE_BYTES, Method, OperationPhase, RpcErrorData, SessionId,
    SessionOperationParams, SessionStatus, TargetIdentity, UserFileAcceptance, UserFileCheck,
};
use serde_json::Value;
use tokio::sync::Notify;

use crate::commands::ImageFormatArg;
use crate::confirm::{Confirm, Decision};
use crate::end::EndSignal;
use crate::exit_codes::{self, Exit};
use crate::lease;
use crate::life::Connected;
use crate::out::{Batch, Out};
use crate::output::{self, Failure, OwnName, Rendered, WARNING_PREFIX, encoded_text, text};
use crate::session::{Ended, event_line, event_text, pick, shown};

/// Request bytes kept free for the JSON around the file
const REQUEST_ROOM_BYTES: usize = 4096;
/// Largest file one request carries (3 bytes are 4 in base64)
///
/// opi-client refuses more, which reads as a lost connection
pub(crate) const MAX_IMAGE_FILE_BYTES: u64 =
    ((MAX_REQUEST_MESSAGE_BYTES - REQUEST_ROOM_BYTES) / 4 * 3) as u64;

/// Flash Program Request
pub struct Program<'a> {
    pub file: &'a Path,
    pub format: Option<ImageFormatArg>,
    pub base_address: Option<u64>,
    pub no_verify: bool,
    pub session: Option<SessionId>,
    pub confirm: Confirm,
}

/// Program flash, format and file checked before sending
pub async fn program(
    connected: &Connected,
    options: &Options,
    asked: &Program<'_>,
    json: bool,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let client = &connected.client;
    let format = format(asked.file, asked.format)?;
    if format == ImageFormat::Raw && asked.base_address.is_none() {
        return Err(Failure::usage(
            "a raw image needs --base-address <address>; nothing was sent",
        ));
    }
    check_file_size(asked.file)?;
    let image = std::fs::read(asked.file).map_err(|error| {
        Failure::usage(&format!(
            "cannot read {}: {error}; nothing was sent",
            asked.file.display()
        ))
    })?;
    let Some((id, status)) = picked(client, asked.session, end).await? else {
        return Ok(interrupted());
    };
    out.send(said(&[flash_line(
        &asked.file.display().to_string(),
        &status,
    )?]))
    .await;
    // Omitted verify means opi-hub default
    let verify = asked.no_verify.then_some(false);
    let base = asked.base_address;
    let resend = image.clone();
    let mut watching = Watching::new(connected, options, out, &status, Method::FlashProgram);
    let leased = send_accepting(
        &mut watching,
        id,
        target(&status)?,
        asked.confirm,
        json,
        out,
        end,
        async move |session: Session<'_>| session.program(format, image, base, verify).await,
        async move |session: Session<'_>, acceptance| {
            session
                .program_accepted(format, resend, base, verify, acceptance)
                .await
        },
    )
    .await?;
    let Some(leased) = leased else {
        return Ok(interrupted());
    };
    finish("flash program", &leased, out).await
}

/// Erase main flash with token from session status, never typed
pub async fn erase(
    connected: &Connected,
    options: &Options,
    session: Option<SessionId>,
    confirm: Confirm,
    json: bool,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let client = &connected.client;
    let Some((id, status)) = picked(client, session, end).await? else {
        return Ok(interrupted());
    };
    let (lines, token) = erase_notice(&status)?;
    out.send(said(&lines)).await;
    // Write notice before prompt, prompt goes to stderr directly
    out.drained().await;
    let target = target(&status)?;
    let what = format!("This erases the main flash of {target}; it cannot be undone.");
    let question = format!("Erase the main flash of {target}? [y/N] ");
    let Some(()) = end
        .before(confirm.ask(&what, &question))
        .await
        .transpose()?
    else {
        return Ok(interrupted());
    };
    let resend = token.clone();
    let mut watching = Watching::new(connected, options, out, &status, Method::FlashErase);
    let leased = send_accepting(
        &mut watching,
        id,
        target,
        confirm,
        json,
        out,
        end,
        async move |session: Session<'_>| session.erase(FlashRegion::Main, Some(token)).await,
        async move |session: Session<'_>, acceptance| {
            session
                .erase_accepted(FlashRegion::Main, Some(resend), acceptance)
                .await
        },
    )
    .await?;
    let Some(leased) = leased else {
        return Ok(interrupted());
    };
    finish("flash erase", &leased, out).await
}

/// Refuse a file too large for one request
///
/// Length from metadata, so a huge file is never read
/// A pipe has length 0 and passes
pub(crate) fn check_file_size(file: &Path) -> Result<(), Failure> {
    // Read after this check reports an unreadable file
    let Ok(metadata) = std::fs::metadata(file) else {
        return Ok(());
    };
    let size = metadata.len();
    if size > MAX_IMAGE_FILE_BYTES {
        return Err(Failure::usage(&format!(
            "{} is {size} bytes, over the {MAX_IMAGE_FILE_BYTES}-byte limit of one request; \
             nothing was sent",
            file.display()
        )));
    }
    Ok(())
}

/// Image format from flag or file extension
pub fn format(file: &Path, flag: Option<ImageFormatArg>) -> Result<ImageFormat, Failure> {
    if let Some(flag) = flag {
        return Ok(match flag {
            ImageFormatArg::Elf => ImageFormat::Elf,
            ImageFormatArg::Hex => ImageFormat::Hex,
            ImageFormatArg::Raw => ImageFormat::Raw,
        });
    }
    let extension = file
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("elf") => Ok(ImageFormat::Elf),
        Some("hex") => Ok(ImageFormat::Hex),
        Some("bin") => Ok(ImageFormat::Raw),
        _ => Err(Failure::usage(&format!(
            "the format of {} is not known from its extension: pass --format elf|hex|raw; \
             nothing was sent",
            file.display()
        ))),
    }
}

/// Session picked and its status, None when a signal comes first
async fn picked(
    client: &Client,
    session: Option<SessionId>,
    end: &mut EndSignal,
) -> Result<Option<(SessionId, SessionStatus)>, Failure> {
    let Some(id) = end.before(pick(client, session)).await.transpose()? else {
        return Ok(None);
    };
    let status = end.before(read_status(client, id)).await.transpose()?;
    Ok(status.map(|status| (id, status)))
}

async fn read_status(client: &Client, id: SessionId) -> Result<SessionStatus, Failure> {
    client
        .session(id)
        .status()
        .await
        .map_err(|error| Failure::client(&error))
}

/// Session target, or the failure for a session with no target
fn identity(status: &SessionStatus) -> Result<&TargetIdentity, Failure> {
    status
        .target
        .as_ref()
        .ok_or_else(|| Failure::no_target(status.session_id))
}

fn target(status: &SessionStatus) -> Result<&str, Failure> {
    identity(status).map(|target| target.probe_rs_target.as_str())
}

/// Lines before erase prompt, then token, both from session status
pub(crate) fn erase_notice(status: &SessionStatus) -> Result<(Vec<String>, EraseToken), Failure> {
    let mut lines = vec![flash_line("erase main flash", status)?];
    let token = EraseToken::for_target(identity(status)?, FlashRegion::Main);
    if token.identity_unverified {
        lines.push(UNVERIFIED_LINE.to_owned());
    }
    Ok((lines, token))
}

const UNVERIFIED_LINE: &str =
    "Target identity is unverified; nothing confirms this is the chip named.";

/// Send under the lease, then close the watch connection
///
/// None when a signal ends it before a request
// Same arguments as send_accepting_watched
#[allow(clippy::too_many_arguments)]
async fn send_accepting(
    watching: &mut Watching<'_>,
    id: SessionId,
    target: &str,
    confirm: Confirm,
    json: bool,
    out: &Out,
    end: &mut EndSignal,
    first: impl AsyncFnOnce(Session<'_>) -> Result<FlashResult, ClientError>,
    accepted: impl AsyncFnOnce(Session<'_>, UserFileAcceptance) -> Result<FlashResult, ClientError>,
) -> Result<Option<lease::Leased<FlashResult>>, Failure> {
    let sent = send_accepting_watched(
        watching, id, target, confirm, json, out, end, first, accepted,
    )
    .await;
    // Closing ends the subscription, no unsubscribe
    if let Some(watch) = &watching.watch {
        watch.client.close().await;
    }
    sent
}

/// Send under lease, ask once on a user file refusal, resend accepted
///
/// Lease released before asking, a refused resend fails, no retry
/// One watch serves both sends
/// None when a signal ends it before a request
#[allow(clippy::too_many_arguments)]
async fn send_accepting_watched(
    watching: &mut Watching<'_>,
    id: SessionId,
    target: &str,
    confirm: Confirm,
    json: bool,
    out: &Out,
    end: &mut EndSignal,
    first: impl AsyncFnOnce(Session<'_>) -> Result<FlashResult, ClientError>,
    accepted: impl AsyncFnOnce(Session<'_>, UserFileAcceptance) -> Result<FlashResult, ClientError>,
) -> Result<Option<lease::Leased<FlashResult>>, Failure> {
    let sent = flash_leased(watching, id, end, async |session: &Session<'_>| {
        with_events(session, json, out, first).await
    })
    .await?;
    let Some(leased) = sent else {
        return Ok(None);
    };
    let (error, release_failure) = match split(leased) {
        Ok(done) => return Ok(Some(done)),
        Err(failed) => *failed,
    };
    let Some((checks, detail)) = user_file_refusal(&error) else {
        return Err(Failure::changing(&error));
    };
    if let Some(failure) = &release_failure {
        let mut note = Batch::default();
        note.note(failure);
        out.send(note).await;
    }
    let what = user_file_what(target, &checks, detail.as_deref());
    let Some(()) = end
        .before(accept_user_file(confirm, &what, out))
        .await
        .transpose()?
    else {
        return Ok(None);
    };
    let acceptance = UserFileAcceptance {
        target: target.to_owned(),
        checks,
    };
    let resent = flash_leased(watching, id, end, async |session: &Session<'_>| {
        with_events(session, json, out, async move |session: Session<'_>| {
            accepted(session, acceptance).await
        })
        .await
    })
    .await?;
    let Some(leased) = resent else {
        return Ok(None);
    };
    split(leased)
        .map(Some)
        .map_err(|failed| Failure::changing(&failed.0))
}

/// Leased result, or the call error with the release note
fn split(
    leased: lease::Leased<Result<FlashResult, ClientError>>,
) -> Result<lease::Leased<FlashResult>, Box<(ClientError, Option<String>)>> {
    match leased.result {
        Ok(result) => Ok(lease::Leased {
            result,
            release_failure: leased.release_failure,
        }),
        Err(error) => Err(Box::new((error, leased.release_failure))),
    }
}

/// Acquire, open watch once, then the call, raced against a signal
///
/// None when a signal comes first
/// No release once the outcome is unknown: the close releases
/// Signal after request cancels, reports the end the watch reads
async fn flash_leased(
    watching: &mut Watching<'_>,
    id: SessionId,
    end: &mut EndSignal,
    call: impl AsyncFnOnce(&Session<'_>) -> Result<FlashResult, ClientError>,
) -> Result<Option<lease::Leased<Result<FlashResult, ClientError>>>, Failure> {
    let client = &watching.connected.client;
    let session = client.session(id);
    let acquire = lease::acquire_owner(&session, "nothing was changed");
    let Some(owner) = end.before(acquire).await.transpose()? else {
        return Ok(None);
    };
    // Subscribed before the request, the hub replays no end
    if !watching.opened {
        watching.opened = true;
        let own = Own {
            connection_id: owner.connection_id,
            kind: watching.kind,
            session: id,
            operation_id: None,
        };
        let Some(watch) = open_watch(watching.connected, watching.options, own, end).await else {
            return Ok(None);
        };
        watching.watch = watch;
    }
    // Call first, its first poll starts writing the request
    let call = call(&session);
    tokio::pin!(call);
    let result = loop {
        tokio::select! {
            biased;
            result = &mut call => break result,
            () = end.recv() => {
                // Closing the flash connection is the cancel
                client.close().await;
                return cut_end(watching).await;
            }
            // Drained while the call runs, so a long flash cannot overflow it
            () = drain(&mut watching.watch), if watching.watch.as_ref().is_some_and(Watch::open) => {}
        }
    };
    if let Err(error) = &result
        && let Some(failure) = unknown_outcome(error)
    {
        return Err(failure);
    }
    let release_failure = lease::release(&session).await;
    Ok(Some(lease::Leased {
        result,
        release_failure,
    }))
}

/// What a flash send needs to read its own end on a second connection
struct Watching<'a> {
    connected: &'a Connected,
    options: &'a Options,
    /// Where the note of a flash that completed after the cut goes
    out: &'a Out,
    /// Wait for the end after a cut, restarted on progress
    bound: Duration,
    kind: Method,
    /// Open tried, so a resend never opens a second watch
    opened: bool,
    watch: Option<Watch>,
}

impl<'a> Watching<'a> {
    fn new(
        connected: &'a Connected,
        options: &'a Options,
        out: &'a Out,
        status: &SessionStatus,
        kind: Method,
    ) -> Self {
        let step = status
            .flash_step_ms
            .map(|step| Duration::from_millis(u64::from(step)));
        Self {
            connected,
            options,
            out,
            bound: options.bounds.flash_call_bound(step).limit,
            kind,
            opened: false,
            watch: None,
        }
    }
}

/// Second connection subscribed before the request, and what it read
struct Watch {
    client: Client,
    events: Events,
    own: Own,
    /// Own end read before a signal
    end: Option<Box<SessionOperationParams>>,
    /// Stream lost before an end
    lost: bool,
}

impl Watch {
    /// Still worth reading: no end and no loss yet
    fn open(&self) -> bool {
        self.end.is_none() && !self.lost
    }

    /// Next step that is not skipped, an own issued id kept
    async fn next(&mut self) -> Step {
        loop {
            let Some(event) = self.events.next().await else {
                return Step::Lost;
            };
            match step(&event, &self.own) {
                Step::Issued(id) => self.own.operation_id = Some(id),
                Step::Skip => {}
                taken @ (Step::End(_) | Step::Progress | Step::Lost) => return taken,
            }
        }
    }
}

/// What an own end must match on the watch
#[derive(Debug, Clone)]
pub(crate) struct Own {
    pub(crate) connection_id: u64,
    pub(crate) kind: Method,
    pub(crate) session: SessionId,
    /// From the own issued event, once seen
    pub(crate) operation_id: Option<u64>,
}

/// Class of one watch event
#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    End(Box<SessionOperationParams>),
    Issued(u64),
    Progress,
    Lost,
    Skip,
}

/// Watch on its own connection, None inside when it cannot open
///
/// Outer None when a signal comes first
/// A failed watch prints nothing, the flash runs as without one
async fn open_watch(
    connected: &Connected,
    options: &Options,
    own: Own,
    end: &mut EndSignal,
) -> Option<Option<Watch>> {
    // Same key as the flash connection, never a dial of its own
    let Ok(client) = end.before(connected.dial.open(options.clone())).await? else {
        return Some(None);
    };
    let Some(subscribed) = end.before(client.subscribe()).await else {
        client.close().await;
        return None;
    };
    let Ok((_, events)) = subscribed else {
        client.close().await;
        return Some(None);
    };
    Some(Some(Watch {
        client,
        events,
        own,
        end: None,
        lost: false,
    }))
}

/// Class of one watch event, own end, issued, progress, loss or skip
pub(crate) fn step(event: &Event, own: &Own) -> Step {
    match event {
        Event::Operation(operation) => operation_step(operation, own),
        Event::FlashProgress(progress) => {
            let ours = progress.session_id == own.session
                && own
                    .operation_id
                    .is_none_or(|id| id == progress.operation_id);
            if ours { Step::Progress } else { Step::Skip }
        }
        Event::Overflowed(_) | Event::ClientOverflowed { .. } | Event::HubStopping(_) => Step::Lost,
        Event::StateChanged(_)
        | Event::ControlChanged(_)
        | Event::TargetRecovered(_)
        | Event::Unknown { .. }
        | Event::Unreadable { .. } => Step::Skip,
    }
}

/// Own operation of the method sent, else skipped
fn operation_step(operation: &SessionOperationParams, own: &Own) -> Step {
    let ours = operation
        .origin
        .as_ref()
        .is_some_and(|origin| origin.connection_id == own.connection_id)
        && operation.operation.kind == Lenient::Known(own.kind);
    if !ours {
        return Step::Skip;
    }
    match (&operation.phase, operation.operation.operation_id) {
        (OperationPhase::Result | OperationPhase::Cancelled, _) => {
            Step::End(Box::new(operation.clone()))
        }
        (OperationPhase::Issued, Some(id)) => Step::Issued(id),
        (OperationPhase::Issued, None)
        | (OperationPhase::Refused | OperationPhase::Unknown(_), _) => Step::Skip,
    }
}

/// Read the watch while the call runs, keeping an end or a loss
async fn drain(watch: &mut Option<Watch>) {
    let Some(watch) = watch else {
        return std::future::pending().await;
    };
    match watch.next().await {
        Step::End(end) => watch.end = Some(end),
        Step::Lost => watch.lost = true,
        Step::Progress | Step::Issued(_) | Step::Skip => {}
    }
}

/// Kept end, else the next own end in the bound restarted on progress
///
/// None when there is no watch, it was lost or the bound passed
async fn after_cut(
    watch: Option<&mut Watch>,
    bound: Duration,
) -> Option<Box<SessionOperationParams>> {
    let watch = watch?;
    if let Some(end) = watch.end.take() {
        return Some(end);
    }
    if watch.lost {
        return None;
    }
    loop {
        match tokio::time::timeout(bound, watch.next()).await {
            Ok(Step::End(end)) => return Some(end),
            Ok(Step::Progress | Step::Issued(_) | Step::Skip) => {}
            Ok(Step::Lost) | Err(_) => return None,
        }
    }
}

/// Outcome of a flash cut after its request, exit 9 when no end comes
async fn cut_end(
    watching: &mut Watching<'_>,
) -> Result<Option<lease::Leased<Result<FlashResult, ClientError>>>, Failure> {
    let Some(end) = after_cut(watching.watch.as_mut(), watching.bound).await else {
        return Err(Failure::flash_unknown(INTERRUPTED_CUT));
    };
    let result = ended(&end)?;
    if matches!(
        result.outcome,
        Lenient::Known(FlashOutcome::Programmed | FlashOutcome::Verified | FlashOutcome::Erased)
    ) {
        let mut note = Batch::default();
        note.note(COMPLETED_AFTER_CUT);
        watching.out.send(note).await;
    }
    // No release, the close released
    Ok(Some(lease::Leased {
        result: Ok(result),
        release_failure: None,
    }))
}

/// Flash result or failure of an own end the watch read
fn ended(end: &SessionOperationParams) -> Result<FlashResult, Failure> {
    match &end.phase {
        OperationPhase::Cancelled => Err(cancelled(end.error.as_ref())),
        OperationPhase::Result => result_end(end),
        OperationPhase::Issued | OperationPhase::Refused | OperationPhase::Unknown(_) => {
            Err(Failure::flash_unknown(INTERRUPTED_CUT))
        }
    }
}

/// Cancelled end, exit 10 unless its data leaves the target uncertain
fn cancelled(data: Option<&RpcErrorData>) -> Failure {
    let stopped = |data: Option<&RpcErrorData>| {
        let mut failure = Failure::client(&ClientError::Hub {
            code: ErrorCode::OperationCancelled,
            message: CANCELLED_CUT.to_owned(),
            data: data.cloned().map(Box::new),
            raw_data: None,
        });
        failure.exit = exit_codes::for_error_code(ErrorCode::OperationCancelled);
        failure
    };
    let Some(data) = data else {
        // A safe-point cancel carries no stop: the target is unchanged
        let mut failure = stopped(None);
        failure.add_data("target_state_uncertain", Value::Bool(false));
        return failure;
    };
    if error_reading(Some(data)).1 {
        return with_hub_data(Failure::flash_unknown(INTERRUPTED_CUT), data).uncertain();
    }
    // Flag false: exit 10 whatever the action, a deadline stop says retry
    stopped(Some(data))
}

/// Result end as a flash result, or the failure with the hub data
///
/// Known opi-hub code exits as its reply would, else exit 9
fn result_end(end: &SessionOperationParams) -> Result<FlashResult, Failure> {
    if let Some(data) = &end.error {
        let reason = [data.code.as_deref(), data.detail.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(": ");
        let message = if reason.is_empty() {
            EVENT_FAILED.to_owned()
        } else {
            format!("{EVENT_FAILED}: {reason}")
        };
        if let Some(code) = end
            .error_code
            .map(ErrorCode::from)
            .filter(|code| !matches!(code, ErrorCode::Unknown(_)))
        {
            return Err(Failure::client(&ClientError::Hub {
                code,
                message,
                data: Some(Box::new(data.clone())),
                raw_data: None,
            }));
        }
        let failure = if error_reading(Some(data)).1 {
            with_hub_data(Failure::flash_unknown(&message), data).uncertain()
        } else {
            with_hub_data(
                Failure::own(Exit::Uncertain, OwnName::OutcomeUnknown, message),
                data,
            )
        };
        return Err(failure);
    }
    let summary = end.summary.as_ref();
    match (
        end.operation.operation_id,
        summary.and_then(|summary| summary.outcome.clone()),
    ) {
        (Some(operation_id), Some(outcome)) => Ok(FlashResult {
            operation_id,
            outcome,
            affected_address: None,
            affected_region: None,
            bytes_written: summary.and_then(|summary| summary.bytes_written),
            warnings: Vec::new(),
        }),
        _ => Err(Failure::flash_unknown(INTERRUPTED_CUT)),
    }
}

/// Failure with the hub error data as sent
fn with_hub_data(mut failure: Failure, data: &RpcErrorData) -> Failure {
    failure.data = serde_json::to_value(data).ok();
    failure
}

const CANCELLED_CUT: &str = "the flash was cancelled before writing began; the target is unchanged";
const COMPLETED_AFTER_CUT: &str = "Ctrl-C came after writing began and the flash completed; \
     a warning about bytes outside boot flash, if any, was not received";
const EVENT_FAILED: &str = "the flash failed after the interrupt";

/// Exit 9 flagged failure of a flash call whose outcome is unknown
fn unknown_outcome(error: &ClientError) -> Option<Failure> {
    if matches!(error, ClientError::Timeout) {
        Some(Failure::flash_unknown(&format!(
            "opi-cli stopped waiting for the flash: {error}"
        )))
    } else if output::connection_lost(error) {
        Some(Failure::changing(error))
    } else {
        None
    }
}

/// Final document of a flash a signal ended before its request
pub(crate) fn interrupted() -> Rendered {
    Rendered {
        json: serde_json::json!({"ended": Ended::Interrupted.name()}),
        human: "flash interrupted: nothing was sent\n".to_owned(),
    }
}

/// Exit 9 flagged at the second signal, the flash outcome unknown
///
/// The lines go to stderr only, the writer may hold stdout
/// Exit waits on them at most `SECOND_SIGNAL_WRITE`, stderr may stall
pub(crate) async fn exit_on_second(mut signal: EndSignal) {
    signal.recv().await;
    signal.recv().await;
    let failure = Failure::flash_unknown(SECOND_SIGNAL_CUT);
    let mut lines = Vec::new();
    let exit = output::print(false, Err(failure), &mut std::io::sink(), &mut lines);
    let (written, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // Ignore closed stderr
        std::io::stderr().write_all(&lines).ok();
        written.send(()).ok();
    });
    // Timeout or done, the exit follows
    wait.recv_timeout(SECOND_SIGNAL_WRITE).ok();
    std::process::exit(i32::from(exit.code()));
}

/// Longest wait on the second-signal lines before the exit
const SECOND_SIGNAL_WRITE: Duration = Duration::from_millis(100);

const INTERRUPTED_CUT: &str = "the flash was interrupted after its request was sent";
const SECOND_SIGNAL_CUT: &str = "a second signal ended opi-cli during the flash";

/// Refused checks and detail of a refusal user may accept, else None
pub(crate) fn user_file_refusal(
    error: &ClientError,
) -> Option<(Vec<UserFileCheck>, Option<String>)> {
    let ClientError::Hub { data, .. } = error else {
        return None;
    };
    let checks = opi_client::accept_failed_checks(data.as_deref())?;
    Some((checks, data.as_ref().and_then(|data| data.detail.clone())))
}

/// Message above the user file question, detail when sent
pub(crate) fn user_file_what(
    target: &str,
    checks: &[UserFileCheck],
    detail: Option<&str>,
) -> String {
    let words: Vec<String> = checks.iter().map(encoded_text).collect();
    let failed = format!("the target {target} failed {}", words.join(", "));
    match detail {
        Some(detail) => format!("{failed}: {detail}"),
        None => failed,
    }
}

pub(crate) const USER_FILE_QUESTION: &str =
    "Flash anyway? Only the debug engine and the readback check this write. [y/N] ";

/// Yes prints the message, else ask, or fail with no terminal
async fn accept_user_file(confirm: Confirm, what: &str, out: &Out) -> Result<(), Failure> {
    if confirm.decision() == Decision::Go {
        out.send(said(&[what.to_owned()])).await;
        return Ok(());
    }
    // Write flash line before prompt, prompt goes to stderr directly
    out.drained().await;
    confirm.ask(what, USER_FILE_QUESTION).await
}

/// Flash line with file, chip, probe and serial from session status
pub fn flash_line(what: &str, status: &SessionStatus) -> Result<String, Failure> {
    let chip = target(status)?;
    let probe = match &status.probe {
        Some(probe) => match &probe.serial {
            Some(serial) => format!(" on probe {} (serial {serial})", probe.selector),
            None => format!(" on probe {}", probe.selector),
        },
        None => String::new(),
    };
    Ok(format!("{what} -> {chip}{probe}"))
}

/// Flash lines on stderr so stdout stays JSON Lines
fn said(lines: &[String]) -> Batch {
    let mut batch = Batch::default();
    for line in lines {
        batch.err(format!("{line}\n"));
    }
    batch
}

/// Run flash call and print events as they arrive
///
/// Callback cannot wait, so events are held and sent beside call
async fn with_events(
    session: &Session<'_>,
    json: bool,
    out: &Out,
    call: impl AsyncFnOnce(Session<'_>) -> Result<FlashResult, ClientError>,
) -> Result<FlashResult, ClientError> {
    let hold = Hold::default();
    let calling = async {
        let result = session
            .call_with_events(call, |event: Event| hold.push(event_batch(json, &event)))
            .await;
        hold.end();
        result
    };
    let (result, ()) = tokio::join!(calling, hold.forward(out));
    result
}

/// Note line of a flash whose progress events were lost
const PROGRESS_LOST: &str = "progress events were lost";

/// Event as JSON Line on stdout or text on stderr, a loss as one note
pub(crate) fn event_batch(json: bool, event: &Event) -> Batch {
    if matches!(event, Event::Overflowed(_) | Event::ClientOverflowed { .. }) {
        let mut batch = Batch::default();
        batch.note(PROGRESS_LOST);
        return batch;
    }
    let (method, params) = event_line(event);
    if json {
        shown(
            true,
            &serde_json::json!({"method": method, "params": params}),
            String::new,
        )
    } else {
        let mut batch = Batch::default();
        batch.err(event_text(&method, &params));
        batch
    }
}

/// Event batches of one call, every one kept until sent
#[derive(Debug, Default)]
struct Hold {
    batches: RefCell<VecDeque<Batch>>,
    ended: Cell<bool>,
    ready: Notify,
}

impl Hold {
    fn push(&self, batch: Batch) {
        self.batches.borrow_mut().push_back(batch);
        self.ready.notify_one();
    }

    /// Call returned, no more events
    fn end(&self) {
        self.ended.set(true);
        self.ready.notify_one();
    }

    /// Send held batches in order until call ended and all are sent
    async fn forward(&self, out: &Out) {
        loop {
            let next = self.batches.borrow_mut().pop_front();
            match next {
                // Closed stdout does not cancel flash, it runs to result
                Some(batch) => {
                    out.send(batch).await;
                }
                None if self.ended.get() => return,
                None => self.ready.notified().await,
            }
        }
    }
}

/// opi-hub result as sent, verify failure exits 8, unknown outcome 9
async fn finish(
    name: &str,
    leased: &lease::Leased<FlashResult>,
    out: &Out,
) -> Result<Rendered, Failure> {
    if let Some(failure) = &leased.release_failure {
        let mut note = Batch::default();
        note.note(failure);
        out.send(note).await;
    }
    let result = &leased.result;
    let json = Failure::encode(result)?;
    let rendered = match &result.outcome {
        Lenient::Known(FlashOutcome::VerifyFailed) => Err(Failure::flash_outcome(json)),
        Lenient::Unknown(word) => Err(Failure::flash_outcome_unknown(word, json)),
        Lenient::Known(
            FlashOutcome::Programmed | FlashOutcome::Verified | FlashOutcome::Erased,
        ) => Ok(Rendered {
            human: format!(
                "{name}: {} (operation {}{})\n",
                text(&json["outcome"]),
                result.operation_id,
                result
                    .bytes_written
                    .map_or_else(String::new, |bytes| format!(", {bytes} bytes written"))
            ),
            json,
        }),
    };
    // A failure prints its warnings from print's error arm
    if rendered.is_ok() && !result.warnings.is_empty() {
        let mut batch = Batch::default();
        for line in &result.warnings {
            batch.err(format!("{WARNING_PREFIX}{line}\n"));
        }
        out.send(batch).await;
    }
    rendered
}
