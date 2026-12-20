//! Print saved session log file as watch does, no opi-hub contact

use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use opi_protocol::{Method, Notification, OperationPhase, SESSION_FILE_FORMAT, SessionFileLine};
use serde_json::{Value, json};

use crate::feed::{self, Feed};
use crate::output::{Failure, Rendered, WARNING_PREFIX};
use crate::sym;

/// Each log line as JSON or feed line, bad line marked, rest go on
pub fn show(
    file: &Path,
    json_lines: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<Rendered, Failure> {
    let opened = std::fs::File::open(file).map_err(|error| sym::unreadable(file, error))?;
    let mut newer = |format: u64| {
        // Ignore closed stderr
        writeln!(
            stderr,
            "{WARNING_PREFIX}{}: session file format {format}; this opi-cli reads format \
             {SESSION_FILE_FORMAT} and may misread it",
            file.display()
        )
        .ok();
    };
    let (events, unread) = show_lines(&mut BufReader::new(opened), json_lines, stdout, &mut newer)
        .map_err(|error| sym::unreadable(file, error))?;
    Ok(Rendered {
        json: json!({"file": file.display().to_string(), "events": events, "unreadable": unread}),
        human: String::new(),
    })
}

/// Show reading of any reader, gives event and unreadable line counts
///
///   newer: called once, with the first newer segment header format
pub(crate) fn show_lines(
    reader: &mut dyn BufRead,
    json_lines: bool,
    stdout: &mut dyn Write,
    newer: &mut dyn FnMut(u64),
) -> std::io::Result<(u64, u64)> {
    let mut feed = Feed::new(false);
    let (mut events, mut unread) = (0_u64, 0_u64);
    let mut warned = false;
    each_line(reader, &mut |line| {
        if let Some((method, params)) = notification(line) {
            events += 1;
            if !warned && let Some(format) = newer_format(&method, &params) {
                warned = true;
                newer(format);
            }
            if json_lines {
                // Ignore closed stdout
                writeln!(stdout, "{}", json!({"method": method, "params": params})).ok();
            } else {
                for text in feed_lines(&mut feed, &method, &params) {
                    writeln!(stdout, "{text}").ok();
                }
            }
        } else {
            unread += 1;
            if json_lines {
                writeln!(stdout, "{}", json!({"unreadable": line})).ok();
            } else {
                for text in feed.flush() {
                    writeln!(stdout, "{text}").ok();
                }
                writeln!(stdout, "?? {line}").ok();
            }
        }
    })?;
    for text in feed.flush() {
        writeln!(stdout, "{text}").ok();
    }
    stdout.flush().ok();
    Ok((events, unread))
}

/// Feed lines for one saved line, file-only lines after open fold
fn feed_lines(feed: &mut Feed, method: &str, params: &Value) -> Vec<String> {
    match SessionFileLine::from_name(method) {
        Some(SessionFileLine::Read) => {
            let (issued, result) = read_events(params);
            let operation = Notification::SessionOperation.name();
            let mut lines = feed.push(operation, &issued);
            lines.extend(feed.push(operation, &result));
            lines
        }
        Some(
            line @ (SessionFileLine::LogSegment
            | SessionFileLine::LogGap
            | SessionFileLine::ReadRepeated),
        ) => {
            let mut lines = feed.flush();
            lines.push(file_line(line, params));
            lines
        }
        Some(SessionFileLine::LogRtt) | None => feed.push(method, params),
    }
}

/// Split merged read into issued and result events
///
///   return: result time is issue time plus duration, none without
fn read_events(params: &Value) -> (Value, Value) {
    let operation =
        json!({"operation_id": params["operation_id"], "kind": Method::DebugReadMemory.name()});
    let summary = &params["summary"];
    let mut asked = serde_json::Map::new();
    for member in ["address", "length", "access_width"] {
        if let Some(value) = summary.get(member) {
            asked.insert(member.to_owned(), value.clone());
        }
    }
    let issued = json!({
        "session_id": params["session_id"], "phase": OperationPhase::Issued, "operation": operation,
        "origin": params["origin"], "time_ms": params["time_ms"], "summary": asked,
    });
    let mut result = json!({
        "session_id": params["session_id"], "phase": OperationPhase::Result, "operation": operation,
        "origin": params["origin"], "duration_ms": params["duration_ms"],
    });
    if let Some(data) = summary.get("data") {
        result["summary"] = json!({"data": data});
    }
    if let (Some(time), Some(duration)) =
        (params["time_ms"].as_u64(), params["duration_ms"].as_u64())
    {
        result["time_ms"] = json!(time.saturating_add(duration));
    }
    (issued, result)
}

/// Segment header, gap or repeated read fold line
fn file_line(line: SessionFileLine, params: &Value) -> String {
    let time = feed::clock(params["time_ms"].as_u64());
    match line {
        SessionFileLine::LogSegment => format!(
            "-- log segment: first event {}, values {}, target {}, probe {}",
            params["first_event_seq"],
            if params["values"] == true {
                "on"
            } else {
                "off"
            },
            params["target"]["probe_rs_target"]
                .as_str()
                .unwrap_or("none"),
            params["probe"]["selector"].as_str().unwrap_or("none")
        ),
        SessionFileLine::LogGap => format!(
            "-- {time} hub log gap: {} events lost ({}-{})",
            params["count"], params["from_event_seq"], params["to_event_seq"]
        ),
        SessionFileLine::ReadRepeated => {
            let summary = &params["summary"];
            format!(
                "-- {time} hub read {} @{} x{}, same value ({}-{}, last {})",
                summary["length"]
                    .as_u64()
                    .map_or_else(|| summary["length"].to_string(), feed::size),
                summary["address"]
                    .as_u64()
                    .map_or_else(|| summary["address"].to_string(), feed::address),
                params["count"],
                params["from_event_seq"],
                params["to_event_seq"],
                feed::clock(params["last_time_ms"].as_u64())
            )
        }
        // feed_lines sends these to the feed
        SessionFileLine::Read | SessionFileLine::LogRtt => unreachable!(),
    }
}

/// Each non-blank line of a session file, non-UTF-8 kept, end trimmed
pub(crate) fn each_line(
    reader: &mut dyn BufRead,
    each: &mut dyn FnMut(&str),
) -> std::io::Result<()> {
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        if reader.read_until(b'\n', &mut bytes)? == 0 {
            return Ok(());
        }
        // Keep non-UTF-8 line, file cut mid-character
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim_end_matches(['\n', '\r']);
        if !line.trim().is_empty() {
            each(line);
        }
    }
}

/// Newer segment header format, read alone
///
/// Other header members may change in newer formats
pub(crate) fn newer_format(method: &str, params: &Value) -> Option<u64> {
    if SessionFileLine::from_name(method) != Some(SessionFileLine::LogSegment) {
        return None;
    }
    params["format"]
        .as_u64()
        .filter(|format| *format > u64::from(SESSION_FILE_FORMAT))
}

/// Notification method and params, none for other lines
pub(crate) fn notification(line: &str) -> Option<(String, Value)> {
    let mut value: Value = serde_json::from_str(line).ok()?;
    let method = value["method"].as_str()?.to_owned();
    if value.get("id").is_some() {
        return None;
    }
    let params = value.get_mut("params").map_or(Value::Null, Value::take);
    Some((method, params))
}
