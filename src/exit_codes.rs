//! Exit codes 0 to 12 and contract error code map

use std::fmt::Write;

use opi_client::{ClientError, error_reading};
use opi_protocol::{ErrorAction, ErrorCode};

/// Exit Status
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Ok,
    Internal,
    Usage,
    Hub,
    Probe,
    State,
    Control,
    Timeout,
    VerifyFailed,
    Uncertain,
    Cancelled,
    RetrySafe,
    FirmwareFailed,
}

impl Exit {
    /// Process exit status
    pub const fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Internal => 1,
            Self::Usage => 2,
            Self::Hub => 3,
            Self::Probe => 4,
            Self::State => 5,
            Self::Control => 6,
            Self::Timeout => 7,
            Self::VerifyFailed => 8,
            Self::Uncertain => 9,
            Self::Cancelled => 10,
            Self::RetrySafe => 11,
            Self::FirmwareFailed => 12,
        }
    }
}

/// Error name of exit 8 (flash verify and memory read-back)
pub(crate) const VERIFY_FAILED: &str = "verify_failed";

/// Exit table of code, name and meaning in number order
///
/// Row 11 meaning from opi-hub error table section 4.1
pub const TABLE: [(Exit, &str, &str); 13] = [
    (Exit::Ok, "ok", "the command did what it was asked"),
    (
        Exit::Internal,
        "internal",
        "an internal error, or an error code this build does not know",
    ),
    (
        Exit::Usage,
        "usage",
        "bad flags or parameters, a confirmation needed but not given, or, for `opi rtt` and `opi semihosting`, stdout cannot be written",
    ),
    (
        Exit::Hub,
        "hub",
        "no opi-hub, the connection closed, the hub stopped during a call, the hub speaks another version, or an OPI release could not be reached or did not match its checksum",
    ),
    (
        Exit::Probe,
        "probe",
        "the probe was lost or not found, or the target's identity is unknown",
    ),
    (
        Exit::State,
        "state",
        "the target or session is not in a state that allows the command, a running opi-hub refuses it, or an update was refused or failed",
    ),
    (
        Exit::Control,
        "control",
        "another client holds control, or opi-hub refused the permission",
    ),
    (
        Exit::Timeout,
        "timeout",
        "the operation or the client's deadline ran out; past the client's deadline a changing command may have run and is flagged uncertain",
    ),
    (
        Exit::VerifyFailed,
        VERIFY_FAILED,
        "a flash verify or a memory read-back failed",
    ),
    (
        Exit::Uncertain,
        "uncertain",
        "the outcome or the target's state is not known",
    ),
    (Exit::Cancelled, "cancelled", "the operation was cancelled"),
    (
        Exit::RetrySafe,
        "retry_safe",
        "opi-hub says this exact call can be sent again; JSON action tells now from after a wait",
    ),
    (
        Exit::FirmwareFailed,
        "firmware_failed",
        "the firmware reported a failure through semihosting `SYS_EXIT`",
    ),
];

/// Exit for contract error code, no wildcard so new code fails build
pub const fn for_error_code(code: ErrorCode) -> Exit {
    match code {
        ErrorCode::ParseError
        | ErrorCode::InvalidRequest
        | ErrorCode::MethodNotFound
        | ErrorCode::InternalError
        | ErrorCode::Unknown(_) => Exit::Internal,
        ErrorCode::InvalidParams => Exit::Usage,
        ErrorCode::ProtocolMismatch => Exit::Hub,
        ErrorCode::TransportLoss | ErrorCode::DetectionFailed | ErrorCode::UnknownTarget => {
            Exit::Probe
        }
        ErrorCode::InvalidState
        | ErrorCode::TargetRecovering
        | ErrorCode::TargetRecoveryFailed
        | ErrorCode::WorkerCrashed
        | ErrorCode::CapabilityUnavailable
        | ErrorCode::QueueFull
        | ErrorCode::TargetLocked
        | ErrorCode::AccessFault
        | ErrorCode::DebugUnitsExhausted => Exit::State,
        ErrorCode::NoController
        | ErrorCode::FlashGateRejected
        | ErrorCode::OriginRejected
        | ErrorCode::Forbidden => Exit::Control,
        ErrorCode::OperationTimeout => Exit::Timeout,
        ErrorCode::CommandOutcomeUnknown | ErrorCode::FlashResetFailed => Exit::Uncertain,
        ErrorCode::OperationCancelled => Exit::Cancelled,
    }
}

/// Exit for failed call or connect
///
/// opi-hub error lacking data, action or uncertainty flag exits 9
/// Exit 9 on uncertain target, 11 on known retry with flag false
pub fn for_client_error(error: &ClientError) -> Exit {
    match error {
        ClientError::Hub { code, data, .. } => match error_reading(data.as_deref()) {
            (_, true) => Exit::Uncertain,
            (ErrorAction::Retry | ErrorAction::RetryLater, false) => Exit::RetrySafe,
            (
                ErrorAction::CheckTarget
                | ErrorAction::AcquireControl
                | ErrorAction::Reattach
                | ErrorAction::ReplugProbe
                | ErrorAction::FixRequest
                | ErrorAction::FixSetup
                | ErrorAction::Confirm
                | ErrorAction::Stop,
                false,
            ) => for_error_code(*code),
        },
        ClientError::Transport(_)
        | ClientError::Closed
        | ClientError::HubStopped(_)
        | ClientError::Incompatible { .. }
        | ClientError::Access(_) => Exit::Hub,
        ClientError::Timeout => Exit::Timeout,
    }
}

/// Exit code docs page generated from table
pub fn markdown_table() -> String {
    let mut out = String::from(
        "# opi exit codes\n\nGenerated from `src/exit_codes.rs` (`TABLE`); do not edit by hand.\n\n\
         | Code | Name | Meaning |\n|---|---|---|\n",
    );
    for (exit, name, meaning) in TABLE {
        // Write to String cannot fail
        let _ = writeln!(out, "| {} | `{name}` | {meaning} |", exit.code());
    }
    out
}
