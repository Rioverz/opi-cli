//! Offline report file: versions, OS, failing session, crash records

mod sessions;
#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-support"))]
pub(crate) use sessions::read_for_fuzzing;

use std::collections::BTreeMap;
use std::fs::{DirEntry, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use opi_crash::{CrashRecord, OPI_MCP_PROGRAM, RECORD_FORMAT};
use opi_protocol::{
    ErrorAction, HUB_LOG_FILE, HUB_LOG_ROLLED_FILE, Lenient, Method, OperationPhase, ProbeKind,
    SESSIONS_DIR, SessionId, TargetIdentity,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sysinfo::System;

use crate::Environment;
use crate::confirm::Confirm;
use crate::exit_codes::Exit;
use crate::life;
use crate::out::{Batch, Out};
use crate::output::{Failure, OwnName, Rendered};

/// Report file cap (8 MiB, whole serialized file)
const REPORT_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Session and crash record window (24 h before create)
const WINDOW: Duration = Duration::from_hours(24);
/// opi-hub version wait (measured 4-22 ms)
const HUB_VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll step of opi-hub version wait
const HUB_VERSION_POLL: Duration = Duration::from_millis(10);
/// Report format, raised only on a breaking change
const REPORT_FORMAT: u32 = 1;
/// Line above the save question
const WARNING: &str = "Crash messages are kept as written and can hold paths or target values; only locations and frames are reduced.";
/// Asked after the warning, only yes saves
const SAVE_QUESTION: &str = "Save it? [y/N] ";

#[derive(Debug, Serialize)]
struct Report {
    format: u32,
    created_ms: u64,
    versions: Versions,
    os: Os,
    session: Option<FailedSession>,
    crash_records: Vec<Value>,
    error_codes: Vec<ErrorEntry>,
    not_collected: Vec<NotCollected>,
}

#[derive(Debug, Serialize)]
struct Versions {
    opi: &'static str,
    opi_hub: Option<Vec<String>>,
    opi_mcp: Option<McpVersion>,
}

/// opi-mcp version and the crash record time it came from
#[derive(Debug, Serialize)]
struct McpVersion {
    version: String,
    time: String,
}

#[derive(Debug, Serialize)]
struct Os {
    name: Option<String>,
    version: Option<String>,
    arch: &'static str,
}

/// Session of the newest failure, no serial or selector
#[derive(Debug, Serialize)]
struct FailedSession {
    session_id: SessionId,
    failed_at_ms: u64,
    probe_kind: Option<ProbeKind>,
    target: TargetIdentity,
}

/// One failed operation, only these members of its error
#[derive(Debug, Serialize)]
struct ErrorEntry {
    time_ms: u64,
    method: Lenient<Method>,
    phase: OperationPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_state_uncertain: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<Lenient<ErrorAction>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct NotCollected {
    word: Missing,
    count: u64,
}

/// What the report leaves out (declaration order is list order)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Missing {
    HubLog,
    SessionText,
    UsbDriver,
    AttachFault,
    OlderCrashRecords,
    OlderErrorCodes,
    Session,
    OpiMcpVersion,
    OpiHubVersion,
    Os,
    CrashRecords,
    ErrorCodes,
    NewerSessionFormat,
}

impl Missing {
    // Meaning line of the report words doc
    #[cfg(test)]
    const fn meaning(self) -> &'static str {
        match self {
            Self::HubLog => {
                "opi-hub log files are never copied; the count is how many are in the log folder"
            }
            Self::SessionText => {
                "session file text is never copied; the count is how many session files were read"
            }
            Self::UsbDriver => "USB driver state is not read",
            Self::AttachFault => "a fault before any session leaves no session record",
            Self::OlderCrashRecords => {
                "crash records left out: older than 24 hours, or over the size cap"
            }
            Self::OlderErrorCodes => "error codes left out over the size cap",
            Self::Session => {
                "no failed session in the last 24 hours, or its probe and target are unknown"
            }
            Self::OpiMcpVersion => "no opi-mcp crash record, so its version is unknown",
            Self::OpiHubVersion => "the opi-hub program was not found or did not answer --version",
            Self::Os => "the OS name or version is unknown",
            Self::CrashRecords => {
                "crash record files or their folder could not be read, or the log folder is unknown"
            }
            Self::ErrorCodes => {
                "session files or their folder could not be read, or the log folder is unknown"
            }
            Self::NewerSessionFormat => {
                "session files read for this report (every segment of a session written in the last \
                 24 hours) in a newer format than this opi-cli reads, so their error codes may be misread; \
                 the count is how many"
            }
        }
    }
}

/// Every not collected word and its meaning, in list order
#[cfg(test)]
pub(crate) fn report_words() -> Vec<(String, &'static str)> {
    use serde::de::value::{Error, U32Deserializer};
    (0..)
        .map_while(|index| Missing::deserialize(U32Deserializer::<Error>::new(index)).ok())
        .map(|word| {
            let text = serde_json::to_value(word)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .expect("a unit variant serializes to a string");
            (text, word.meaning())
        })
        .collect()
}

// Everything create reads, given so tests can fix it
#[derive(Debug)]
struct Inputs<'a> {
    log_dir: Option<&'a Path>,
    hub: Option<&'a Path>,
    now_ms: u64,
    max_bytes: usize,
    hub_wait: Duration,
}

/// Show the report, ask, then save it create-new
pub async fn create(
    output: &Path,
    confirm: Confirm,
    json: bool,
    environment: &Environment,
    out: &Out,
) -> Result<Rendered, Failure> {
    if json && !confirm.yes {
        return Err(Failure::usage(
            "--json needs --yes: the report is not shown to ask about it",
        ));
    }
    // A dangling link counts as existing
    if output.symlink_metadata().is_ok() {
        return Err(output_exists(output));
    }
    let paths = life::hub_paths(environment).ok();
    let hub = life::find_hub(environment);
    let inputs = Inputs {
        log_dir: paths.as_ref().map(|paths| paths.log_dir.as_path()),
        hub: hub.as_deref(),
        now_ms: unix_ms(SystemTime::now()),
        max_bytes: REPORT_MAX_BYTES,
        hub_wait: HUB_VERSION_TIMEOUT,
    };
    let (bytes, not_collected) = gather(&inputs);
    if !json {
        let mut batch = Batch::default();
        batch.out(bytes.clone());
        batch.err(format!("{WARNING}\n"));
        out.send(batch).await;
        // Report before prompt, prompt goes to stderr directly
        out.drained().await;
    }
    let what = format!("This saves the report as shown to {}.", output.display());
    let answer = confirm.ask(&what, SAVE_QUESTION).await;
    save(output, &bytes, answer)?;
    if !json {
        let mut batch = Batch::default();
        batch.err(format!(
            "opi: report saved to {} ({} bytes)\n",
            output.display(),
            bytes.len()
        ));
        out.send(batch).await;
    }
    Ok(Rendered {
        json: json!({
            "file": output.display().to_string(),
            "bytes": bytes.len(),
            "not_collected": not_collected,
        }),
        human: String::new(),
    })
}

// Report bytes and the not collected list
fn gather(inputs: &Inputs) -> (Vec<u8>, Vec<NotCollected>) {
    let from = inputs
        .now_ms
        .saturating_sub(u64::try_from(WINDOW.as_millis()).unwrap_or(u64::MAX));
    let mut missing = BTreeMap::from([
        (Missing::HubLog, 0),
        (Missing::SessionText, 0),
        (Missing::UsbDriver, 1),
        (Missing::AttachFault, 1),
    ]);
    let mut add = |word: Missing, count: u64| {
        if count > 0 {
            *missing.entry(word).or_insert(0) += count;
        }
    };
    let opi_hub = inputs
        .hub
        .and_then(|program| hub_version(program, inputs.hub_wait));
    add(Missing::OpiHubVersion, u64::from(opi_hub.is_none()));
    let os = Os {
        name: System::name(),
        version: System::os_version(),
        arch: std::env::consts::ARCH,
    };
    add(
        Missing::Os,
        u64::from(os.name.is_none() || os.version.is_none()),
    );
    let (mut session, mut error_codes, mut crash_records, mut opi_mcp) =
        (None, Vec::new(), Vec::new(), None);
    if let Some(log_dir) = inputs.log_dir {
        let hub_logs = [HUB_LOG_FILE, HUB_LOG_ROLLED_FILE]
            .iter()
            .filter(|name| log_dir.join(name).exists())
            .count();
        add(Missing::HubLog, hub_logs as u64);
        let scan = sessions::scan(&log_dir.join(SESSIONS_DIR), from, inputs.now_ms);
        add(Missing::SessionText, scan.read);
        add(Missing::ErrorCodes, scan.unreadable);
        add(Missing::NewerSessionFormat, scan.newer_format);
        session = scan.failing;
        error_codes = scan.errors;
        let records = crash_records_of(log_dir, from);
        add(Missing::CrashRecords, records.unreadable);
        add(Missing::OlderCrashRecords, records.older);
        crash_records = records.shown;
        opi_mcp = records.opi_mcp;
    } else {
        add(Missing::CrashRecords, 1);
        add(Missing::ErrorCodes, 1);
    }
    add(Missing::Session, u64::from(session.is_none()));
    add(Missing::OpiMcpVersion, u64::from(opi_mcp.is_none()));
    let mut report = Report {
        format: REPORT_FORMAT,
        created_ms: inputs.now_ms,
        versions: Versions {
            opi: env!("CARGO_PKG_VERSION"),
            opi_hub,
            opi_mcp,
        },
        os,
        session,
        crash_records,
        error_codes,
        not_collected: Vec::new(),
    };
    loop {
        report.not_collected = missing
            .iter()
            .map(|(&word, &count)| NotCollected { word, count })
            .collect();
        let bytes = render(&report);
        let Some(mut excess) = bytes
            .len()
            .checked_sub(inputs.max_bytes)
            .filter(|&excess| excess > 0)
        else {
            return (bytes, report.not_collected);
        };
        // Oldest crash records, then oldest error codes, newest stays
        let (word, dropped) = if report.crash_records.len() > 1 {
            (
                Missing::OlderCrashRecords,
                drop_oldest(&mut report.crash_records, &mut excess),
            )
        } else if report.error_codes.len() > 1 {
            (
                Missing::OlderErrorCodes,
                drop_oldest(&mut report.error_codes, &mut excess),
            )
        } else {
            return (bytes, report.not_collected);
        };
        *missing.entry(word).or_insert(0) += dropped;
    }
}

// Drop oldest, never the last, until sizes cover the excess
fn drop_oldest<T: Serialize>(items: &mut Vec<T>, excess: &mut usize) -> u64 {
    let mut dropped = 0;
    while *excess > 0 && items.len() > 1 {
        let item = items.remove(0);
        let size = serde_json::to_vec(&item).map_or(0, |bytes| bytes.len());
        *excess = excess.saturating_sub(size);
        dropped += 1;
    }
    dropped
}

fn render(report: &Report) -> Vec<u8> {
    // Plain structs and Values, cannot fail
    let mut bytes = serde_json::to_vec_pretty(report).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// Crash records of the crash folder
#[derive(Debug, Default)]
struct Records {
    /// Records of the window plus the newest, oldest first, as read
    shown: Vec<Value>,
    older: u64,
    unreadable: u64,
    opi_mcp: Option<McpVersion>,
}

// Read record files, a file that is no record is counted
//   from: window start (Unix ms)
fn crash_records_of(log_dir: &Path, from: u64) -> Records {
    let mut records = Records::default();
    let dir = opi_crash::diagnostics_dir(log_dir);
    // Time text, last write, record as read
    let mut read: Vec<(CrashRecord, u64, Value)> = Vec::new();
    for entry in entries(&dir, &mut records.unreadable) {
        let Ok(meta) = entry.metadata() else {
            records.unreadable += 1;
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let path = Some(entry.path());
        let parsed = path
            .filter(|_| meta.len() <= REPORT_MAX_BYTES as u64)
            .and_then(|path| {
                let bytes = std::fs::read(path).ok()?;
                let record: CrashRecord = serde_json::from_slice(&bytes).ok()?;
                let value: Value = serde_json::from_slice(&bytes).ok()?;
                let written = unix_ms(meta.modified().ok()?);
                (record.format == RECORD_FORMAT).then_some((record, written, value))
            });
        match parsed {
            Some(record) => read.push(record),
            None => records.unreadable += 1,
        }
    }
    read.sort_by(|(left, ..), (right, ..)| left.time.cmp(&right.time));
    records.opi_mcp = read
        .iter()
        .rev()
        .find(|(record, ..)| record.program == OPI_MCP_PROGRAM)
        .map(|(record, ..)| McpVersion {
            version: record.version.clone(),
            time: record.time.clone(),
        });
    let last = read.len().saturating_sub(1);
    for (index, (_, written, value)) in read.into_iter().enumerate() {
        if written >= from || index == last {
            records.shown.push(value);
        } else {
            records.older += 1;
        }
    }
    records
}

// Folder entries, missing folder adds 0, other folder errors add 1
//   unreadable: count of folders and entries that could not be listed
fn entries(dir: &Path, unreadable: &mut u64) -> Vec<DirEntry> {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(_) => {
            *unreadable += 1;
            return Vec::new();
        }
    };
    listing
        .filter_map(|entry| {
            if entry.is_err() {
                *unreadable += 1;
            }
            entry.ok()
        })
        .collect()
}

// opi-hub program version lines, none on failed run or timeout
//   program: opi-hub program found by opi-cli rule
//   wait:    longest wait for its exit
fn hub_version(program: &Path, wait: Duration) -> Option<Vec<String>> {
    let mut child = Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < wait => std::thread::sleep(HUB_VERSION_POLL),
            _ => {
                child.kill().ok();
                child.wait().ok();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    // About 200 bytes, the exited child cannot block the read
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    (!lines.is_empty()).then_some(lines)
}

// Write report on yes, never over an existing file
//   answer: outcome of the confirm step
fn save(file: &Path, bytes: &[u8], answer: Result<(), Failure>) -> Result<(), Failure> {
    answer?;
    let mut opened = opi_crash::private_file(OpenOptions::new().write(true).create_new(true))
        .open(file)
        .map_err(|error| {
            if error.kind() == ErrorKind::AlreadyExists {
                output_exists(file)
            } else {
                unwritable(file, &error)
            }
        })?;
    opened
        .write_all(bytes)
        .map_err(|error| unwritable(file, &error))
}

/// Report file exists, exit 2
fn output_exists(file: &Path) -> Failure {
    Failure::own(
        Exit::Usage,
        OwnName::OutputExists,
        format!("{} exists; nothing was written", file.display()),
    )
}

/// Report file cannot be written, exit 2
fn unwritable(file: &Path, error: &std::io::Error) -> Failure {
    Failure::own(
        Exit::Usage,
        OwnName::UnwritableFile,
        format!("cannot write {}: {error}", file.display()),
    )
}

/// Unix ms of a time, 0 before 1970
pub(crate) fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}
