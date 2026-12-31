//! Command output, one JSON document or human text, errors on stderr

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use opi_client::{AccessError, ClientError};
use opi_protocol::{
    DiscoveryRecord, ErrorAction, ErrorCode, HUB_LOG_FILE, HubStateReason, Method, RPC_API_VERSION,
    RpcErrorData, SessionId,
};
use serde_json::{Value, json};

use crate::SESSION_VARIABLE;
use crate::exit_codes::{self, Exit};
use crate::life::{HUB_OUTPUT_LOG, HUB_START_TIMEOUT};

/// JSON schema name, bumped only on breaking change
pub const SCHEMA: &str = "opi-cli/1";

/// Start of every warning line on stderr
pub(crate) const WARNING_PREFIX: &str = "opi: warning: ";

/// Warning words when the target may have changed
pub(crate) const UNCERTAIN_WARNING: &str =
    "the target may have changed; check its state before going on";

/// Next step after a flash whose outcome nobody knows
const AFTER: &str = "opi-cli's exit closes the connection, so opi-hub asks the flash to cancel, which is \
     clean only before the write began: the flash may have stopped or completed. Check the target \
     with `opi session status` and run the flash again (a program reads its image back) before running it";

/// Next step after a verify whose outcome nobody knows
const AFTER_VERIFY: &str = "nothing was written to flash, but the core may be reset or halted. Check it with \
     `opi session status`, and run `opi debug reset` before running it";

/// Command result as JSON and human text
#[derive(Debug)]
pub struct Rendered {
    pub json: Value,
    pub human: String,
}

/// Text table, column padded to its widest cell, two spaces apart
///
/// Width is the byte length of each cell, line ends trimmed
pub(crate) fn text_table<const N: usize>(header: [&str; N], rows: Vec<[String; N]>) -> String {
    let mut widths = header.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let mut out = String::new();
    for row in std::iter::once(header.map(str::to_owned)).chain(rows) {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        // String write cannot fail
        let _ = writeln!(out, "{}", cells.join("  ").trim_end());
    }
    out
}

/// Contract enum as wire name
pub(crate) fn encoded_text(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value).map_or_else(|_| "-".to_owned(), |value| text(&value))
}

/// JSON string unquoted, other values as JSON
pub(crate) fn text(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// Own-name enum, its text and the list of all, from one list
macro_rules! own_names {
    ($($variant:ident => $name:expr,)+) => {
        /// Name of an opi-cli own failure
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum OwnName {
            $($variant,)+
        }

        impl OwnName {
            /// Every own name, in list order
            #[cfg(test)]
            pub(crate) const ALL: &[Self] = &[$(Self::$variant,)+];

            /// Printed name
            pub(crate) const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

own_names! {
    AmbiguousProbe => "ambiguous_probe",
    BadResult => "bad_result",
    ConfirmationNeeded => "confirmation_needed",
    ConnectionClosed => "connection_closed",
    FirmwareFailed => "firmware_failed",
    FlashOutcomeUnknown => "flash_outcome_unknown",
    HubAccess => "hub_access",
    HubExited => "hub_exited",
    HubNotRunning => "hub_not_running",
    HubProgramNotFound => "hub_program_not_found",
    HubRunning => "hub_running",
    HubStartFailed => "hub_start_failed",
    HubStillRunning => "hub_still_running",
    HubStillStarting => "hub_still_starting",
    HubStopped => "hub_stopped",
    HubUnreachable => "hub_unreachable",
    Internal => "internal",
    Interrupted => "interrupted",
    NoGdbDoor => "no_gdb_door",
    NoProbe => "no_probe",
    NoSymbol => "no_symbol",
    NoSymbolTable => "no_symbol_table",
    NoTarget => "no_target",
    NoUserDirectory => "no_user_directory",
    NotConfirmed => "not_confirmed",
    NotElf => "not_elf",
    NotHalted => "not_halted",
    NotTheHub => "not_the_hub",
    OutcomeUnknown => "outcome_unknown",
    OutputExists => "output_exists",
    ProbeNeeded => "probe_needed",
    ProtocolMismatch => "protocol_mismatch",
    ReleaseMismatch => "release_mismatch",
    ReleaseUnreachable => "release_unreachable",
    SessionControlled => "session_controlled",
    SessionClosed => "session_closed",
    SessionNeeded => "session_needed",
    StdoutClosed => "stdout_closed",
    TargetStateUncertain => "target_state_uncertain",
    Timeout => "timeout",
    Transport => "transport",
    UnknownProbe => "unknown_probe",
    UnknownSession => "unknown_session",
    UnreadableFile => "unreadable_file",
    UnwritableFile => "unwritable_file",
    UpdateFailed => "update_failed",
    UpdateRefused => "update_refused",
    Usage => "usage",
    VerifyFailed => exit_codes::VERIFY_FAILED,
}

/// Command failure and its exit
#[derive(Debug)]
pub struct Failure {
    pub exit: Exit,
    /// opi-hub error code, None for client-side failure
    pub code: Option<i32>,
    name: String,
    pub message: String,
    pub data: Option<Value>,
    /// Own failure's action, printed where a hub failure prints its action
    action: Option<ErrorAction>,
    /// Text-mode stdout written before the error line (opi doctor)
    report: Option<String>,
}

impl Failure {
    /// Printed name, own or opi-hub code
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Client-side failure with no code and no data
    pub(crate) fn own(exit: Exit, name: OwnName, message: String) -> Self {
        Self {
            exit,
            code: None,
            name: name.as_str().to_owned(),
            message,
            data: None,
            action: None,
            report: None,
        }
    }

    /// Setup that leaves no usable probe (opi doctor): exit 4, action `fix_setup`, the doctor document as data
    ///
    ///   name: `no_probe` or the hub's finding kind
    pub(crate) fn setup(name: &str, message: String, data: Value, report: String) -> Self {
        Self {
            exit: Exit::Probe,
            code: None,
            name: name.to_owned(),
            message,
            data: Some(data),
            action: Some(ErrorAction::FixSetup),
            report: Some(report),
        }
    }

    /// Same failure, with text-mode stdout written before its error line
    pub(crate) fn with_report(mut self, report: String) -> Self {
        self.report = Some(report);
        self
    }

    /// No hub named or discovered
    pub fn hub_not_running() -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubNotRunning,
            "no opi-hub is running: `opi hub start` starts one, or name one with --hub or OPI_HUB_URL"
                .to_owned(),
        )
    }

    /// Discovered hub does not answer status
    pub fn not_answering(discovery: &Path, record: &DiscoveryRecord, why: &str) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubUnreachable,
            format!(
                "opi-hub in {} (pid {}) does not answer at {}: {}; run the command again, and \
                 if it keeps failing, `opi hub stop --force` ends it, with its sessions and any \
                 running flash",
                discovery.display(),
                record.pid,
                record.endpoint,
                why
            ),
        )
    }

    /// No per-user hub directory
    pub fn no_user_directory(reason: &str) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::NoUserDirectory,
            format!("no per-user opi-hub directory: {reason}"),
        )
    }

    /// No hub program to start
    pub fn hub_program_not_found() -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubProgramNotFound,
            "no opi-hub is running, and none can be started: no opi-hub next to the opi executable \
             or on PATH"
                .to_owned(),
        )
    }

    /// opi-hub program did not start
    pub fn cannot_start(program: &Path, error: &std::io::Error) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubStartFailed,
            format!("cannot start {}: {error}", program.display()),
        )
    }

    /// Started hub silent past start wait, left running
    pub fn still_starting(log_dir: &Path) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubStillStarting,
            format!(
                "opi-hub is still starting after {} s; it keeps starting, and the next command \
                 finds it. Its log: {}",
                HUB_START_TIMEOUT.as_secs(),
                hub_logs(log_dir)
            ),
        )
    }

    /// Started hub exited before answering, with what this start wrote
    pub fn hub_exited(status: &str, log_dir: &Path, output: &str) -> Self {
        let last = output_tail(output)
            .map(|tail| {
                // A cut line keeps its "...", other text ends in one period
                let end = if tail.ends_with('.') { "" } else { "." };
                format!(" Its last output: {tail}{end}")
            })
            .unwrap_or_default();
        Self::own(
            Exit::Hub,
            OwnName::HubExited,
            format!(
                "opi-hub exited ({status}) before it answered.{last} Its log: {}",
                hub_logs(log_dir)
            ),
        )
    }

    /// opi-hub still runs after the kill wait, to the tenth
    pub fn still_running(endpoint: &str, log_dir: &Path, waited: Duration) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubStillRunning,
            past_wait(endpoint, "still runs after", waited, log_dir),
        )
    }

    /// Stopped hub record still there after the stop wait
    pub(crate) fn record_left(endpoint: &str, log_dir: &Path, waited: Duration) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubStillRunning,
            past_wait(
                endpoint,
                "has not removed its record after",
                waited,
                log_dir,
            ),
        )
    }

    /// opi-hub still runs, its kill not sent: names the pid, no wait
    pub(crate) fn kill_not_sent(endpoint: &str, pid: u32, log_dir: &Path) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubStillRunning,
            hub_state(
                endpoint,
                &format!("still runs: the kill of pid {pid} could not be sent"),
                log_dir,
            ),
        )
    }

    /// A running hub refuses the command, it must be stopped first
    pub(crate) fn hub_running(message: String) -> Self {
        Self::own(Exit::State, OwnName::HubRunning, message)
    }

    /// Flag combination not taken
    pub fn usage(message: &str) -> Self {
        Self::own(Exit::Usage, OwnName::Usage, message.to_owned())
    }

    /// Force stop with no discovery file
    pub fn no_record(discovery: &Path) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::HubNotRunning,
            format!(
                "no opi-hub record at {}: nothing to end",
                discovery.display()
            ),
        )
    }

    /// Process is not the recorded hub, nothing killed
    pub fn not_the_hub(reason: &str) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::NotTheHub,
            format!("{reason}; nothing was ended"),
        )
    }

    /// Not the hub, plus the way out if that record's hub has ended
    pub(crate) fn with_delete_step(mut self, discovery: &Path) -> Self {
        self.message = format!(
            "{}. If the opi-hub of that record no longer runs, delete {}.",
            self.message,
            discovery.display()
        );
        self
    }

    /// Not the hub, plus the way out for a running hub of another Hub API
    pub(crate) fn with_end_by_hand_step(mut self, endpoint: &str) -> Self {
        self.message = format!(
            "{}. End the opi-hub of another Hub API that answers at {endpoint} by hand.",
            self.message
        );
        self
    }

    /// Yes needed with no terminal and no yes flag
    pub fn confirmation_needed(what: &str) -> Self {
        Self::own(
            Exit::Usage,
            OwnName::ConfirmationNeeded,
            format!(
                "{}; no terminal to ask on: pass --yes to go ahead; nothing was done",
                what.trim_end_matches('.')
            ),
        )
    }

    /// Flash verify failed, exit 8 with opi-hub flash result as data
    pub fn flash_outcome(result: Value) -> Self {
        let mut failure = Self::own(
            Exit::VerifyFailed,
            OwnName::VerifyFailed,
            "the image was written but does not read back the same".to_owned(),
        );
        failure.data = Some(result);
        failure
    }

    /// Flash differs from the image of a verify, exit 8 as `flash_outcome`
    pub(crate) fn flash_differs(result: Value) -> Self {
        let mut failure = Self::flash_outcome(result);
        "the target's flash does not match the image; nothing was written"
            .clone_into(&mut failure.message);
        failure
    }

    /// Unknown flash outcome, exit 9 with opi-hub flash result as data
    ///
    /// Data marks target state uncertain
    pub(crate) fn flash_outcome_unknown(word: &str, mut result: Value) -> Self {
        result["target_state_uncertain"] = Value::Bool(true);
        let mut failure = Self::own(
            Exit::Uncertain,
            OwnName::FlashOutcomeUnknown,
            format!(
                "the flash outcome \"{word}\" is not one this opi-cli knows; the flash is not taken as good"
            ),
        );
        failure.data = Some(result);
        failure
    }

    /// Flash cut, outcome unknown, exit 9 with the target flagged
    pub(crate) fn flash_unknown(cut: &str) -> Self {
        Self::own(
            Exit::Uncertain,
            OwnName::OutcomeUnknown,
            format!("{cut}; {AFTER}"),
        )
        .uncertain()
    }

    /// Verify cut, outcome unknown, exit 9 with the target flagged
    pub(crate) fn verify_unknown(cut: &str) -> Self {
        let mut failure = Self::flash_unknown(cut);
        failure.message = format!("{cut}; {AFTER_VERIFY}");
        failure
    }

    /// Same failure with the target state flagged uncertain in its data
    pub(crate) fn uncertain(mut self) -> Self {
        self.add_data("target_state_uncertain", Value::Bool(true));
        self
    }

    /// Member added to the data object, other members kept
    pub(crate) fn add_data(&mut self, name: &str, value: Value) {
        match &mut self.data {
            Some(Value::Object(data)) => {
                data.insert(name.to_owned(), value);
            }
            other => *other = Some(json!({ name: value })),
        }
    }

    /// Memory read-back differs, exit 8 naming the first byte
    ///
    /// Read is none when the read-back stopped short of that byte
    pub(crate) fn read_back(operation_id: u64, address: u64, wrote: u8, read: Option<u8>) -> Self {
        let message = match read {
            Some(read) => format!(
                "the write was acknowledged (operation {operation_id}) but {address:#x} reads back {read:#04x}, not {wrote:#04x}"
            ),
            None => format!(
                "the write was acknowledged (operation {operation_id}) but {address:#x} was not read back (the block is truncated)"
            ),
        };
        let mut failure = Self::own(Exit::VerifyFailed, OwnName::VerifyFailed, message);
        failure.data = Some(json!({
            "operation_id": operation_id,
            "address": address,
            "wrote": wrote,
            "read": read,
        }));
        failure
    }

    /// Session has no identified target
    pub fn no_target(id: SessionId) -> Self {
        Self::own(
            Exit::State,
            OwnName::NoTarget,
            format!("session {id} has no identified target; nothing was flashed"),
        )
    }

    /// User answered no
    pub fn not_confirmed() -> Self {
        Self::own(
            Exit::Usage,
            OwnName::NotConfirmed,
            "not confirmed; nothing was done".to_owned(),
        )
    }

    /// opi-hub lists no probe
    pub fn no_probe() -> Self {
        Self::own(
            Exit::Probe,
            OwnName::NoProbe,
            "opi-hub lists no probe: connect one and try again".to_owned(),
        )
    }

    /// Several probes and none named, never guess
    pub fn probe_needed(candidates: &[String]) -> Self {
        Self::own(
            Exit::Usage,
            OwnName::ProbeNeeded,
            format!(
                "{} probes are listed; name one with --probe <selector|serial|kind|serial-prefix>:{}",
                candidates.len(),
                joined(candidates)
            ),
        )
    }

    /// Named probe not listed
    pub fn unknown_probe(wanted: &str, candidates: &[String]) -> Self {
        Self::own(
            Exit::Usage,
            OwnName::UnknownProbe,
            format!(
                "no listed probe has the selector, serial, kind or serial prefix {wanted}; listed:{}",
                joined(candidates)
            ),
        )
    }

    /// Named probe matches several, never guess
    pub fn ambiguous_probe(wanted: &str, matches: &[String]) -> Self {
        Self::own(
            Exit::Usage,
            OwnName::AmbiguousProbe,
            format!(
                "{} listed probes match --probe {wanted}; name one by its selector:{}",
                matches.len(),
                joined(matches)
            ),
        )
    }

    /// No session named and not exactly one usable
    pub fn session_needed(open: &[String], usable: usize) -> Self {
        let message = match (open.len(), usable) {
            (0, _) => "no session is open: `opi session attach` opens one".to_owned(),
            (detached, 0) => format!(
                "no usable session: {detached} detached; `opi session attach` opens one:{}",
                joined(open)
            ),
            (count, _) => format!(
                "{count} sessions are open; name one with --session <id>:{}",
                joined(open)
            ),
        };
        Self::own(Exit::Usage, OwnName::SessionNeeded, message)
    }

    /// Named session not open
    pub fn unknown_session(id: SessionId, open: &[String]) -> Self {
        Self::own(
            Exit::Usage,
            OwnName::UnknownSession,
            format!("session {id} is not open; open:{}", joined(open)),
        )
    }

    /// Same failure, naming the session variable when its session is gone
    pub(crate) fn naming_session_variable(mut self) -> Self {
        let own = [OwnName::UnknownSession, OwnName::SessionClosed];
        let reason = self.data.as_ref().map(|data| &data["code"]);
        if own.iter().any(|name| name.as_str() == self.name)
            || reason.is_some_and(|reason| *reason == HubStateReason::UnknownSession.as_str())
        {
            self.message = format!(
                "{}; the session is from {SESSION_VARIABLE}",
                self.message.trim_end_matches('.')
            );
        }
        self
    }

    /// Detached but target state uncertain
    pub fn target_state_uncertain(id: SessionId, outcome: &str, result: Value) -> Self {
        let mut failure = Self::own(
            Exit::Uncertain,
            OwnName::TargetStateUncertain,
            format!("detached session {id} ({outcome}), but the target's state is uncertain"),
        );
        failure.data = Some(result);
        failure
    }

    /// Session watch cannot go on, cause kept
    pub fn watch_closed(events: u64, error: &ClientError, read_timeout: Duration) -> Self {
        let cause = if connection_lost(error) {
            lost_connection(error, read_timeout)
        } else {
            error.to_string()
        };
        Self::own(
            Exit::Hub,
            OwnName::ConnectionClosed,
            format!("the watch stopped after {events} event(s): {cause}"),
        )
    }

    /// RTT reading connection lost or no read answered, cause kept
    pub fn rtt_closed(error: &ClientError, read_timeout: Duration) -> Self {
        Self::reading_closed(error, "RTT reading", read_timeout)
    }

    /// Reading connection lost or no read answered, `what` names it
    pub(crate) fn reading_closed(error: &ClientError, what: &str, read_timeout: Duration) -> Self {
        Self::own(
            Exit::Hub,
            OwnName::ConnectionClosed,
            format!("{what} stopped: {}", lost_connection(error, read_timeout)),
        )
    }

    /// Firmware error exit by semihosting, exit 12, run document as data
    pub(crate) fn firmware_failed(document: Value) -> Self {
        let mut failure = Self::own(
            Exit::FirmwareFailed,
            OwnName::FirmwareFailed,
            "the firmware reported a failure through semihosting SYS_EXIT".to_owned(),
        );
        failure.data = Some(document);
        failure
    }

    /// RTT down channel took no byte until give-up
    pub fn rtt_down_full(channel: u32) -> Self {
        Self::own(
            Exit::Timeout,
            OwnName::Timeout,
            format!(
                "RTT down channel {channel} is full: the target took no byte, so the rest of the input was not sent"
            ),
        )
    }

    /// RTT run ended with the --until text not seen, run document as data
    pub(crate) fn rtt_not_seen(exit: Exit, name: OwnName, not_seen: &str, document: Value) -> Self {
        let message = format!("{}: {not_seen}", name.as_str());
        let mut failure = Self::own(exit, name, message);
        failure.data = Some(document);
        failure
    }

    /// Session-changing call failed, target flagged when it may have run
    ///
    /// Lost connection means outcome unknown, exit 9
    /// Client deadline passed keeps exit 7, the call may still have run
    /// Bad result and opi-hub error keep their usual exits
    pub fn changing(error: &ClientError) -> Self {
        let mut failure = Self::client(error);
        let lost = connection_lost(error);
        if lost {
            failure.exit = Exit::Uncertain;
            OwnName::OutcomeUnknown
                .as_str()
                .clone_into(&mut failure.name);
            failure.message = format!(
                "the connection failed during the call, which may have taken effect: {error}; \
                 `opi session list` shows the sessions now"
            );
        }
        if lost || matches!(error, ClientError::Timeout) {
            failure = failure.uncertain();
        }
        failure
    }

    /// Connect failed with no answer, handshake or version
    ///
    /// Timeout exits 3 like a refused connect
    pub fn connect(endpoint: &str, error: &ClientError) -> Self {
        if let ClientError::Incompatible { api_version, .. } = error {
            return Self::incompatible(endpoint, None, api_version);
        }
        let mut failure = Self::client(error);
        if matches!(
            error,
            ClientError::Transport(_)
                | ClientError::Closed
                | ClientError::HubStopped(_)
                | ClientError::Timeout
                | ClientError::Access(AccessError::NoSecureConnection { .. })
        ) {
            failure.exit = Exit::Hub;
            OwnName::HubUnreachable
                .as_str()
                .clone_into(&mut failure.name);
            failure.message = format!("no opi-hub answers at {endpoint}: {error}");
        }
        failure
    }

    /// Hub of another Hub API, no command sent
    ///
    /// A pid names a hub found by its record, None one named
    pub(crate) fn incompatible(endpoint: &str, pid: Option<u32>, api_version: &str) -> Self {
        let (hub, next) = match pid {
            Some(pid) => (
                format!("the opi-hub at {endpoint} (pid {pid})"),
                INCOMPATIBLE_RECORD_NEXT,
            ),
            None => (
                format!("the opi-hub at {endpoint}"),
                INCOMPATIBLE_NAMED_NEXT,
            ),
        };
        Self::own(
            Exit::Hub,
            OwnName::ProtocolMismatch,
            incompatible_message(&hub, api_version, next),
        )
    }

    /// Call failed
    pub fn client(error: &ClientError) -> Self {
        let exit = exit_codes::for_client_error(error);
        match error {
            ClientError::Hub {
                code,
                message,
                data,
                raw_data,
            } => Self {
                exit,
                code: Some(code.code()),
                name: error_name(*code),
                message: with_flash_retry(
                    next_step(
                        *code,
                        message,
                        data.as_ref().and_then(|data| data.code.as_deref()),
                    ),
                    data.as_deref(),
                ),
                data: raw_data
                    .clone()
                    .or_else(|| serde_json::to_value(data.as_ref()?).ok()),
                action: None,
                report: None,
            },
            ClientError::Transport(_) if bad_result(error) => {
                Self::local(exit, OwnName::BadResult, error)
            }
            ClientError::Transport(_) => Self::local(exit, OwnName::Transport, error),
            ClientError::Closed => Self::local(exit, OwnName::ConnectionClosed, error),
            ClientError::HubStopped(_) => Self::local(exit, OwnName::HubStopped, error),
            ClientError::Timeout => Self::local(exit, OwnName::Timeout, error),
            // Every connect names its endpoint, this arm only matches
            ClientError::Incompatible { api_version, .. } => Self::own(
                exit,
                OwnName::ProtocolMismatch,
                incompatible_message("the opi-hub", api_version, INCOMPATIBLE_NAMED_NEXT),
            ),
            ClientError::Access(_) => Self::local(exit, OwnName::HubAccess, error),
        }
    }

    /// Typed result as JSON, encode failure is internal error
    pub fn encode(result: &impl serde::Serialize) -> Result<Value, Self> {
        serde_json::to_value(result)
            .map_err(|error| Self::internal(format!("the result does not encode: {error}")))
    }

    /// Fault in opi-cli itself
    pub(crate) fn internal(message: String) -> Self {
        Self::own(Exit::Internal, OwnName::Internal, message)
    }

    fn local(exit: Exit, name: OwnName, error: &ClientError) -> Self {
        Self::own(exit, name, error.to_string())
    }
}

/// Connection lost under a call, changing call may have taken effect
pub(crate) fn connection_lost(error: &ClientError) -> bool {
    match error {
        ClientError::Transport(_) => !bad_result(error),
        ClientError::Closed | ClientError::HubStopped(_) => true,
        ClientError::Hub { .. }
        | ClientError::Timeout
        | ClientError::Incompatible { .. }
        | ClientError::Access(_) => false,
    }
}

/// Lost connection text, close or silence past client read timeout
fn lost_connection(error: &ClientError, read_timeout: Duration) -> String {
    format!(
        "the connection to opi-hub was lost: it closed, or the hub answered nothing for {} s: {error}",
        read_timeout.as_secs()
    )
}

/// Unreadable result, by opi-client accessor
pub(crate) fn bad_result(error: &ClientError) -> bool {
    error.unreadable_result().is_some()
}

/// opi-hub message plus next step for a lost or releasing probe
fn next_step(code: ErrorCode, message: &str, reason: Option<&str>) -> String {
    let step = match (code, reason) {
        (ErrorCode::TransportLoss, Some("target_lost" | "probe_disconnected")) => {
            "opi session status shows what became of the session"
        }
        (_, Some("probe_releasing")) => {
            "the last session's worker is still stopping: try again in a few seconds"
        }
        _ => return message.to_owned(),
    };
    format!("{}; {step}", message.trim_end_matches('.'))
}

/// Message plus where uncertain flash stopped and what to run again
fn with_flash_retry(message: String, data: Option<&RpcErrorData>) -> String {
    let Some(data) = data else {
        return message;
    };
    let mut added = Vec::new();
    if let Some(last) = &data.last_progress {
        added.push(format!(
            "; stopped in {} at {} of {} bytes",
            last.stage.as_str(),
            last.bytes_done,
            last.total_bytes
        ));
    }
    match data.next_step.as_deref().and_then(Method::from_name) {
        Some(Method::FlashProgram) => added.push(
            "; the flash may be partly written; run the flash again (it verifies by default)"
                .to_owned(),
        ),
        Some(Method::FlashErase) => added.push("; run the erase again".to_owned()),
        Some(
            Method::HubStatus
            | Method::HubNegotiate
            | Method::HubStop
            | Method::HubDoctor
            | Method::ProbeList
            | Method::ProbeVtref
            | Method::ProbeTemperature
            | Method::TargetList
            | Method::TargetSearch
            | Method::TargetResolve
            | Method::SessionAttach
            | Method::SessionDetach
            | Method::SessionList
            | Method::SessionStatus
            | Method::SessionCapabilities
            | Method::SessionSubscribe
            | Method::SessionAcquireControl
            | Method::SessionReleaseControl
            | Method::SessionForceControl
            | Method::DebugHalt
            | Method::DebugRun
            | Method::DebugStep
            | Method::DebugReset
            | Method::DebugResetHalt
            | Method::DebugListRegisters
            | Method::DebugReadRegister
            | Method::DebugWriteRegister
            | Method::DebugReadMemory
            | Method::DebugWriteMemory
            | Method::DebugSetBreakpoint
            | Method::DebugClearBreakpoint
            | Method::DebugSetWatchpoint
            | Method::DebugClearWatchpoint
            | Method::DebugLoadDebugInfo
            | Method::DebugStackTrace
            | Method::FlashVerify
            | Method::GdbInfo
            | Method::RttSubscribe
            | Method::RttUnsubscribe
            | Method::RttRead
            | Method::RttWrite
            | Method::UploadCreate
            | Method::UploadAppend
            | Method::UploadDiscard
            | Method::SemihostingRead,
        )
        | None => {}
    }
    if added.is_empty() {
        message
    } else {
        format!("{}{}", message.trim_end_matches('.'), added.concat())
    }
}

/// Items on one line, leading space, semicolon separated
fn joined(items: &[String]) -> String {
    if items.is_empty() {
        String::new()
    } else {
        format!(" {}", items.join("; "))
    }
}

/// Message as one line, breaks joined and words kept
pub fn one_line(message: &str) -> String {
    let mut text = String::new();
    for part in message
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        if !text.is_empty() {
            // A finished sentence or a label runs on with a space
            text.push_str(if text.ends_with([':', '.', '!', '?']) {
                " "
            } else {
                "; "
            });
        }
        text.push_str(part);
    }
    text
}

/// Usage error line with clap message, tip and where usage is
///
///   command: command the arguments name
///   return:  one line, group without command never shows help
pub fn usage_error(error: &clap::Error, command: &str) -> String {
    use clap::error::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    ) {
        return format!("{command} needs a command; {command} --help lists them");
    }
    // Drop usage block and more information line
    let rendered = error.render().to_string();
    let text: Vec<&str> = rendered
        .lines()
        .take_while(|line| !line.starts_with("Usage:") && !line.starts_with("For more information"))
        .collect();
    let text = one_line(&text.join("\n"));
    let text = text.strip_prefix("error: ").unwrap_or(&text);
    format!("{text}; {command} --help shows the usage")
}

/// opi-hub past a wait: its state, the wait to the tenth, its logs
fn past_wait(endpoint: &str, state: &str, waited: Duration, log_dir: &Path) -> String {
    hub_state(
        endpoint,
        &format!("{state} {:.1} s", waited.as_secs_f64()),
        log_dir,
    )
}

/// opi-hub at its endpoint in a state, then its logs
fn hub_state(endpoint: &str, state: &str, log_dir: &Path) -> String {
    format!(
        "opi-hub at {endpoint} {state}. Its log: {}",
        hub_logs(log_dir)
    )
}

/// Most lines of hub output a failure message shows
const OUTPUT_TAIL_LINES: usize = 3;

/// Most characters of one hub output line a failure message shows
const OUTPUT_LINE_CHARS: usize = 200;

/// Last non-empty lines of hub output on one line, None when all blank
///
/// Each line is cut to `OUTPUT_LINE_CHARS`, a cut line ends in "..."
pub(crate) fn output_tail(output: &str) -> Option<String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let first = lines.len().saturating_sub(OUTPUT_TAIL_LINES);
    let shown: Vec<String> = lines[first..]
        .iter()
        .map(|line| match line.char_indices().nth(OUTPUT_LINE_CHARS) {
            Some((cut, _)) => format!("{}...", &line[..cut]),
            None => (*line).to_owned(),
        })
        .collect();
    (!shown.is_empty()).then(|| shown.join("; "))
}

/// opi-hub logs, own log and started hub output
fn hub_logs(log_dir: &Path) -> String {
    format!(
        "{} and {}",
        log_dir.join(HUB_LOG_FILE).display(),
        log_dir.join(HUB_OUTPUT_LOG).display()
    )
}

/// Error code name in snake case, unknown code is unknown
pub fn error_name(code: ErrorCode) -> String {
    if let ErrorCode::Unknown(_) = code {
        return "unknown".to_owned();
    }
    let mut name = String::new();
    for (index, character) in format!("{code:?}").chars().enumerate() {
        if character.is_ascii_uppercase() {
            if index > 0 {
                name.push('_');
            }
            name.push(character.to_ascii_lowercase());
        } else {
            name.push(character);
        }
    }
    name
}

/// Error view members from opi-hub error data
///
/// Member absent or unreadable gives null
/// Own failure gives null, flag true on exit 7 or 9 if data uncertain
/// Unknown action word reads stop, data keeps the word
fn error_view(failure: &Failure) -> [(&'static str, Value); 5] {
    let data = failure.data.as_ref();
    let typed = failure
        .code
        .and(data)
        .and_then(RpcErrorData::read_lenient)
        .and_then(|(read, _)| serde_json::to_value(read).ok());
    let member = |name: &str| {
        typed
            .as_ref()
            .and_then(|read| read.get(name))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let uncertain = if failure.code.is_some() {
        member("target_state_uncertain")
    } else if matches!(failure.exit, Exit::Timeout | Exit::Uncertain)
        && data.is_some_and(|data| data["target_state_uncertain"] == true)
    {
        Value::Bool(true)
    } else {
        Value::Null
    };
    [
        ("reason", member("code")),
        // An own failure's action where a hub failure prints its own
        (
            "action",
            match failure.action {
                Some(action) if typed.is_none() => json!(action),
                _ => known_action(member("action")),
            },
        ),
        ("target_state_uncertain", uncertain),
        ("origin", member("origin")),
        ("detail", member("detail")),
    ]
}

/// Action word as known, else stop (opi-hub ERRORS.md rule 5)
fn known_action(action: Value) -> Value {
    match action {
        Value::String(word) if serde_json::from_value::<ErrorAction>(json!(word)).is_err() => {
            json!(ErrorAction::Stop)
        }
        action => action,
    }
}

/// Print command outcome and give its exit
pub fn print(
    json: bool,
    outcome: Result<Rendered, Failure>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Exit {
    // Ignore closed stdout or stderr
    match outcome {
        Ok(rendered) => {
            if json {
                let document = json!({"schema": SCHEMA, "ok": true, "result": rendered.json});
                writeln!(stdout, "{document}").ok();
            } else {
                write!(stdout, "{}", rendered.human).ok();
            }
            Exit::Ok
        }
        Err(failure) => {
            // One-line error in text and JSON
            let message = one_line(&failure.message);
            let view = error_view(&failure);
            if let (false, Some(report)) = (json, &failure.report) {
                write!(stdout, "{report}").ok();
            }
            if json {
                let mut error = json!({
                    "code": failure.code,
                    "name": failure.name,
                    "message": message,
                    "data": failure.data,
                });
                for (name, value) in &view {
                    error[*name] = value.clone();
                }
                let document = json!({"schema": SCHEMA, "ok": false, "error": error});
                writeln!(stdout, "{document}").ok();
            }
            writeln!(stderr, "opi: error: {message}").ok();
            let [(_, reason), (_, action), (_, uncertain), ..] = &view;
            if let (Some(reason), Some(action)) = (reason.as_str(), action.as_str()) {
                writeln!(stderr, "opi: reason {reason}, action {action}").ok();
            }
            if *uncertain == true {
                writeln!(stderr, "{WARNING_PREFIX}{UNCERTAIN_WARNING}").ok();
            }
            let warnings = failure
                .data
                .as_ref()
                .and_then(|data| data["warnings"].as_array());
            for line in warnings.into_iter().flatten().filter_map(Value::as_str) {
                writeln!(stderr, "{WARNING_PREFIX}{line}").ok();
            }
            failure.exit
        }
    }
}

/// Next step for an incompatible hub found by its record
const INCOMPATIBLE_RECORD_NEXT: &str = "Check that opi and the opi-hub it starts (the one next to opi, else \
     the first on PATH) are from the same release, update the older one if not, and try again. If this error stays, \
     end the running hub with `opi hub stop --force`: its sessions end and a flash it runs is cut.";

/// Next step for an incompatible hub named by URL
const INCOMPATIBLE_NAMED_NEXT: &str = "Connect to an opi-hub of this release.";

/// Incompatible hub message: who, both API versions, next step
fn incompatible_message(hub: &str, api_version: &str, next: &str) -> String {
    format!(
        "{hub} uses Hub API {api_version} and this opi uses {RPC_API_VERSION}, so no command was \
         sent. {next}"
    )
}
