//! Session files of the window: failing session and error codes

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use opi_protocol::{
    Notice, Notification, OperationPhase, ProbeKind, SegmentHeader, SessionFileLine,
    SessionFileName, SessionId, SessionOperation, SessionStateChanged, TargetIdentity,
};
use serde_json::Value;

use super::{ErrorEntry, FailedSession, entries, unix_ms};
use crate::log;

/// What the session files of the window hold
#[derive(Debug, Default)]
pub(super) struct Scan {
    pub failing: Option<FailedSession>,
    /// Failed operations of the window, newest last
    pub errors: Vec<ErrorEntry>,
    /// Session files opened
    pub read: u64,
    /// Files or folder that could not be read
    pub unreadable: u64,
    /// Session files in a newer format than this opi-cli reads
    pub newer_format: u64,
}

/// Session files (segment number, none if live), newest write
type Files = (Vec<(Option<u64>, PathBuf)>, u64);

/// Probe kind and target of a session at some line
type Identity = (Option<ProbeKind>, TargetIdentity);

/// Newest failure and identities of one session
#[derive(Debug, Default)]
struct Group {
    current: Option<Identity>,
    header: Option<Identity>,
    failure: Option<(u64, SessionId, Option<Identity>)>,
}

// Failing session and error codes of files last written in the window
//   dir:  session folder
//   from: window start (Unix ms)
//   now:  window end (Unix ms)
pub(super) fn scan(dir: &Path, from: u64, now: u64) -> Scan {
    let mut scan = Scan::default();
    let mut groups: BTreeMap<(u64, SessionId), Files> = BTreeMap::new();
    for entry in entries(dir, &mut scan.unreadable) {
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(SessionFileName::parse) else {
            continue;
        };
        let Ok(written) = entry.metadata().and_then(|meta| meta.modified()) else {
            scan.unreadable += 1;
            continue;
        };
        let group = groups.entry((name.start, name.session)).or_default();
        group.0.push((name.segment, entry.path()));
        group.1 = group.1.max(unix_ms(written));
    }
    let mut read = Vec::new();
    for (mut files, written) in groups.into_values() {
        if written < from {
            continue;
        }
        // Rolled segments by number, then the live one
        files.sort_by_key(|(segment, _)| (segment.is_none(), *segment));
        let mut group = Group::default();
        for (_, path) in &files {
            read_file(path, from, now, &mut group, &mut scan);
        }
        read.push(group);
    }
    scan.failing = failing(read);
    scan.errors.sort_by_key(|entry| entry.time_ms);
    scan
}

// Newest failure of the groups, header identity as fallback
fn failing(groups: Vec<Group>) -> Option<FailedSession> {
    let mut newest: Option<(u64, SessionId, Option<Identity>)> = None;
    for group in groups {
        if let Some((time, session_id, held)) = group.failure
            && newest.as_ref().is_none_or(|(newest, ..)| time >= *newest)
        {
            newest = Some((time, session_id, held.or(group.header)));
        }
    }
    newest.and_then(|(failed_at_ms, session_id, identity)| {
        let (probe_kind, target) = identity?;
        Some(FailedSession {
            session_id,
            failed_at_ms,
            probe_kind,
            target,
        })
    })
}

// Read one session file line by line into its group
fn read_file(path: &Path, from: u64, now: u64, group: &mut Group, scan: &mut Scan) {
    let Ok(file) = File::open(path) else {
        scan.unreadable += 1;
        return;
    };
    scan.read += 1;
    let errors = &mut scan.errors;
    match read_lines(&mut BufReader::new(file), from, now, group, errors) {
        Ok(newer) => scan.newer_format += u64::from(newer),
        Err(_) => scan.unreadable += 1,
    }
}

// Read session file lines of any reader into its group
//   return: whether any segment header has a newer format
fn read_lines(
    reader: &mut dyn BufRead,
    from: u64,
    now: u64,
    group: &mut Group,
    errors: &mut Vec<ErrorEntry>,
) -> std::io::Result<bool> {
    let mut newer = false;
    log::each_line(reader, &mut |line| {
        if let Some((method, params)) = log::notification(line) {
            newer |= log::newer_format(&method, &params).is_some();
            read_line(&method, params, from, now, group, errors);
        }
    })?;
    Ok(newer)
}

/// Error entry count and failing session of one file (fuzz entry)
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn read_for_fuzzing(bytes: &[u8]) -> (usize, Option<SessionId>) {
    let (mut group, mut errors) = (Group::default(), Vec::new());
    let _newer = read_lines(&mut &bytes[..], 0, u64::MAX, &mut group, &mut errors)
        .expect("a byte slice reader never fails");
    let failing = failing(vec![group]);
    (errors.len(), failing.map(|session| session.session_id))
}

// Identity or failure of one line, unread lines skipped
fn read_line(
    method: &str,
    params: Value,
    from: u64,
    now: u64,
    group: &mut Group,
    errors: &mut Vec<ErrorEntry>,
) {
    match Notification::from_name(method) {
        Some(Notification::SessionStateChanged) => {
            let Ok(changed) =
                serde_json::from_value::<<SessionStateChanged as Notice>::Params>(params)
            else {
                return;
            };
            let status = changed.status;
            if let Some(target) = status.target {
                group.current = Some((status.probe.map(|probe| probe.kind), target));
            }
        }
        Some(Notification::SessionOperation) => {
            let Ok(operation) =
                serde_json::from_value::<<SessionOperation as Notice>::Params>(params)
            else {
                return;
            };
            let failed = match operation.phase {
                OperationPhase::Result => operation.error.is_some(),
                OperationPhase::Refused => true,
                OperationPhase::Issued | OperationPhase::Cancelled | OperationPhase::Unknown(_) => {
                    false
                }
            };
            let Some(time) = operation.time_ms.filter(|time| (from..=now).contains(time)) else {
                return;
            };
            if !failed {
                return;
            }
            let error = operation.error.unwrap_or_default();
            errors.push(ErrorEntry {
                time_ms: time,
                method: operation.operation.kind,
                phase: operation.phase,
                code: error.code,
                target_state_uncertain: error.target_state_uncertain,
                action: error.action,
            });
            if group
                .failure
                .as_ref()
                .is_none_or(|(newest, ..)| time >= *newest)
            {
                group.failure = Some((time, operation.session_id, group.current.clone()));
            }
        }
        // File-only lines (segment header) are no notification
        None => {
            if SessionFileLine::from_name(method) == Some(SessionFileLine::LogSegment)
                && let Ok(SegmentHeader {
                    target: Some(target),
                    probe,
                    ..
                }) = serde_json::from_value(params)
            {
                group.header = Some((probe.map(|probe| probe.kind), target));
            }
        }
        // Hold no identity or failure
        Some(
            Notification::SessionControlChanged
            | Notification::FlashProgress
            | Notification::SessionTargetRecovered
            | Notification::SessionSubscriptionOverflowed
            | Notification::HubStopping,
        ) => {}
    }
}
