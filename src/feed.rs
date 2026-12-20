//! Feed lines, one human line per session event with GDB reads folded

use std::fmt::Write as _;

use opi_protocol::{
    FlashOutcome, HubStopCause, Lenient, Method, Notification, OperationPhase, OperationSummary,
    OwnerKind, SessionId, SessionSnapshot,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::output::{UNCERTAIN_WARNING, text};

/// GDB read fold gap, both opi-hub clock gap and watch quiet time
pub const FOLD_GAP_MS: u64 = 25;

/// Wire member of first lost event seq
pub(crate) const FIRST_LOST_EVENT_SEQ: &str = "first_lost_event_seq";

/// Feed section of commands doc
#[cfg(test)]
pub const DOC: &str = "
## Feed lines

`opi session watch` (text mode) and `opi log show` print one line per event:
`<op> <time> <who> <text>`.

- `<op>`: `#<operation id>`, or `--` for a refusal and a line with no command.
- `<time>`: opi-hub's clock, `HH:MM:SS.mmm` in UTC (`--:--:--.---` when the hub sent none).
- `<who>`: the client that sent the command (its name, else `conn-<id>`, or `gdb`),
  `hub` for answers, progress and state, `key` for a change of control.
- `-- <time> hub state <run_state>[ (<stop_reason>)][ (<detached_reason>)]`: the session's run state,
  why it stopped and why it detached, each when the hub sent one.
- `-- <time> hub stopping: <cause>; closes <n> session(s)`: the hub is stopping and closes those sessions;
  `<time>` is this computer's clock when the notice arrived (the notice carries none).
- `-- <time> watch subscribed again: <n> event(s) lost (<from>-<to>)`: after an overflow the watch
  subscribed again; `<n>` counts the hub's events since the last one received, for any session,
  and the new snapshot follows. `<time>` is this computer's clock.
- Without `--session`, `opi session watch` starts each line with the session id's last 8 hex digits.
- A GDB memory read the hub ran as consecutive blocks prints as one issued and one result line,
  `read <size> @<address> (<n> reads)`; `--json` prints every event.

```
#12 16:00:01.000 cli flash_program 56 KiB @0x08000000 (raw)
#12 16:00:01.020 hub program 28 KiB / 56 KiB
#12 16:00:07.360 hub ok 6.36 s, 57344 bytes written
-- 16:00:09.002 cli debug_halt refused no_controller: held by gdb (gdb) since 16:00:08
-- 16:00:10.500 key gdb -> cli (force: \"bench reset\")
```

## Session files

opi-hub saves each session's events as `<start>-<session>.jsonl` in `sessions/` under its `log_dir`
(`opi hub status` names it), rolled into numbered segments `.jsonl.1`, `.jsonl.2` and on.
`opi log show <file>` prints one file; run it on each segment, `.jsonl.1` first, then the
`.jsonl` file last. A line it cannot read prints as `?? <line>`.

A saved file also has lines `opi session watch` never prints:

- `-- log segment: first event <n>, values <on|off>, target <target|none>, probe <probe|none>`
  starts each segment; `values on` means the hub saved the bytes each read returned.
  A header whose `format` is newer than this opi-cli reads still prints, with a warning on stderr.
- `-- <time> hub log gap: <n> events lost (<from>-<to>)`: events the hub could not save.
- `-- <time> hub read <size> @<address> x<n>, same value (<from>-<to>, last <time>)`: `<n>` reads
  of the same memory that returned the same value, saved as one line.
- A memory read prints its issued and result lines, the result with the bytes when the file
  has them.
";

/// Feed line for one event without session column
///
/// Unknown methods, kinds, phases and members print as sent
pub fn feed_line(method: &str, params: &Value) -> String {
    let time = clock(params["time_ms"].as_u64());
    match Notification::from_name(method) {
        Some(Notification::SessionOperation) => operation_line(params, &time),
        Some(Notification::FlashProgress) => format!(
            "{} {time} hub {}",
            op(params["operation_id"].as_u64()),
            progress_text(params)
        ),
        Some(Notification::SessionControlChanged) => {
            let how = text(&params["how"]);
            let why = match params["reason"].as_str() {
                Some(reason) => format!("{how}: \"{reason}\""),
                None => how,
            };
            format!(
                "-- {time} key {} -> {} ({why})",
                owner(&params["from"]),
                owner(&params["to"])
            )
        }
        Some(Notification::SessionStateChanged) => {
            let status = &params["status"];
            let mut line = format!("-- {time} hub state {}", text(&status["run_state"]));
            for member in ["stop_reason", "detached_reason"] {
                if let Some(reason) = status[member].as_str() {
                    // String write cannot fail
                    let _ = write!(line, " ({reason})");
                }
            }
            line
        }
        Some(Notification::SessionTargetRecovered) => {
            format!("-- {time} hub {}", recovered_text(params))
        }
        Some(Notification::SessionSubscriptionOverflowed | Notification::HubStopping) | None => {
            format!("-- {time} hub {method} {params}")
        }
    }
}

/// `hub.stopping` feed line, clock read when the notice arrives
pub fn stopping_line(params: &Value, now_ms: u64) -> String {
    format!(
        "-- {} hub stopping: {}",
        clock(Some(now_ms)),
        stopping_text(params)
    )
}

/// Stop cause and session count, for the feed line and event text
///
/// An unreadable cause prints as sent, an unreadable count as `?`
pub(crate) fn stopping_text(params: &Value) -> String {
    let stop = &params["stop"];
    let cause = serde_json::from_value::<HubStopCause>(stop.clone())
        .map_or_else(|_| stop.to_string(), |cause| cause.to_string());
    let count = params["sessions"]
        .as_array()
        .map_or_else(|| "?".to_owned(), |sessions| sessions.len().to_string());
    format!("{cause}; closes {count} session(s)")
}

/// Flash stage and bytes done of total, for feed line and event text
pub(crate) fn progress_text(params: &Value) -> String {
    format!(
        "{} {} / {}",
        text(&params["stage"]),
        size_of(&params["bytes_done"]),
        size_of(&params["total_bytes"])
    )
}

/// Recovery reason and target epoch, for the feed line and event text
pub(crate) fn recovered_text(params: &Value) -> String {
    format!(
        "recovered: {} (target epoch {})",
        text(&params["reason"]),
        text(&params["target_epoch"])
    )
}

fn operation_line(params: &Value, time: &str) -> String {
    let id = op(params["operation"]["operation_id"].as_u64());
    let kind = text(&params["operation"]["kind"]);
    let summary = &params["summary"];
    let duration = params["duration_ms"].as_u64().map(duration);
    match word::<OperationPhase>(&params["phase"]) {
        Some(OperationPhase::Issued) => {
            let parts = issued_parts(summary);
            let mut line = format!("{id} {time} {} {}", who(&params["origin"]), name(&kind));
            for part in parts {
                line.push(' ');
                line.push_str(&part);
            }
            line
        }
        Some(OperationPhase::Result) if !params["error"].is_null() => format!(
            "{id} {time} hub failed {}{}",
            refusal(&params["error"]),
            duration.map_or_else(String::new, |duration| format!(", {duration}"))
        ),
        Some(OperationPhase::Result) => {
            let word = match word::<Lenient<FlashOutcome>>(&summary["outcome"]) {
                Some(Lenient::Known(FlashOutcome::Verified)) | None => "ok".to_owned(),
                Some(
                    Lenient::Known(
                        FlashOutcome::Programmed
                        | FlashOutcome::VerifyFailed
                        | FlashOutcome::Erased,
                    )
                    | Lenient::Unknown(_),
                ) => text(&summary["outcome"]),
            };
            let mut parts: Vec<String> = duration.into_iter().collect();
            parts.extend(result_parts(summary));
            if parts.is_empty() {
                format!("{id} {time} hub {word}")
            } else {
                format!("{id} {time} hub {word} {}", parts.join(", "))
            }
        }
        Some(OperationPhase::Cancelled) => format!(
            "{id} {time} hub cancelled{}{}",
            duration.map_or_else(String::new, |duration| format!(" {duration}")),
            cancel_reading(&params["error"])
        ),
        Some(OperationPhase::Refused) => format!(
            "{id} {time} {} {} refused {}",
            who(&params["origin"]),
            name(&kind),
            refusal(&params["error"])
        ),
        Some(OperationPhase::Unknown(_)) | None => {
            format!("{id} {time} hub {} {}", name(&kind), text(&params["phase"]))
        }
    }
}

/// Closed-set word read only from a JSON string
fn word<'a, T: Deserialize<'a>>(value: &'a Value) -> Option<T> {
    value.as_str()?;
    T::deserialize(value).ok()
}

/// Issued summary parts in fixed order
fn issued_parts(summary: &Value) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(register) = summary["register"].as_str() {
        parts.push(register.to_owned());
    }
    if let Some(value) = summary["value"].as_u64() {
        parts.push(format!("= {}", address(value)));
    }
    for member in ["image_bytes", "length"] {
        if let Some(bytes) = summary[member].as_u64() {
            parts.push(size(bytes));
        }
    }
    for member in ["base_address", "address"] {
        if let Some(at) = summary[member].as_u64() {
            parts.push(format!("@{}", address(at)));
        }
    }
    if let Some(bytes) = data(summary) {
        parts.push(bytes);
    }
    if let Some(format) = summary["format"].as_str() {
        parts.push(format!("({format})"));
    }
    for member in ["region", "breakpoint_kind", "access"] {
        if let Some(word) = summary[member].as_str() {
            parts.push(word.to_owned());
        }
    }
    parts
}

/// Result summary parts after duration
fn result_parts(summary: &Value) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(bytes) = data(summary) {
        parts.push(bytes);
    }
    if let Some(register) = summary["register"].as_str() {
        parts.push(register.to_owned());
    }
    if let Some(value) = summary["value"].as_u64() {
        parts.push(format!("= {}", address(value)));
    }
    if let Some(reason) = summary["stop_reason"].as_str() {
        parts.push(format!("stopped: {reason}"));
    }
    if let Some(bytes) = summary["bytes_written"].as_u64() {
        parts.push(format!("{bytes} bytes written"));
    }
    parts
}

/// Value bytes as hex pairs decoded by contract type
fn data(summary: &Value) -> Option<String> {
    let encoded = summary.get("data")?;
    let decoded = serde_json::from_value::<OperationSummary>(json!({"data": encoded}))
        .ok()?
        .data?;
    Some(
        decoded
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Refusal text with code, detail, key holder and since when
fn refusal(error: &Value) -> String {
    let mut line = error["code"]
        .as_str()
        .map_or_else(|| "error".to_owned(), str::to_owned);
    // String write cannot fail
    if let Some(detail) = error["detail"].as_str() {
        let _ = write!(line, ": {detail}");
    }
    if !error["holder"].is_null() {
        let _ = write!(line, ": held by {}", owner(&error["holder"]));
        if let Some(hold) = error["hold"].as_str() {
            let _ = write!(line, " ({hold})");
        }
        if let Some(since) = error["since_ms"].as_u64() {
            let _ = write!(line, " since {}", &clock(Some(since))[..8]);
        }
    }
    line
}

/// Reason and action of a cancel, warning words when uncertain
///
/// Empty when the error member has no reason or action
fn cancel_reading(error: &Value) -> String {
    let (Some(reason), Some(action)) = (error["code"].as_str(), error["action"].as_str()) else {
        return String::new();
    };
    let mut part = format!(": {reason}, action {action}");
    if error["target_state_uncertain"] == true {
        // String write cannot fail
        let _ = write!(part, "; {UNCERTAIN_WARNING}");
    }
    part
}

/// Operation id column, dashes when none
fn op(id: Option<u64>) -> String {
    id.map_or_else(|| "--".to_owned(), |id| format!("#{id}"))
}

/// Clock in UTC, dashes when none
pub(crate) fn clock(time_ms: Option<u64>) -> String {
    let Some(ms) = time_ms else {
        return "--:--:--.---".to_owned();
    };
    let day = (ms / 1000) % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        day / 3600,
        day / 60 % 60,
        day % 60,
        ms % 1000
    )
}

/// Origin label, else gdb, connection id or hub
fn who(origin: &Value) -> String {
    if let Some(label) = origin["client_id"].as_str() {
        return label.to_owned();
    }
    if gdb_kind(origin) {
        return "gdb".to_owned();
    }
    origin["connection_id"]
        .as_u64()
        .map_or_else(|| "hub".to_owned(), |id| format!("conn-{id}"))
}

/// Key holder label, none for nobody
fn owner(owner: &Value) -> String {
    if owner.is_null() {
        return "none".to_owned();
    }
    who(owner)
}

/// Method name as one word with dots as underscores
fn name(kind: &str) -> String {
    kind.replace('.', "_")
}

fn size_of(value: &Value) -> String {
    value.as_u64().map_or_else(|| text(value), size)
}

/// Byte size in B, KiB or MiB with at most one decimal
pub fn size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    let (unit, name) = match bytes {
        0..KIB => return format!("{bytes} B"),
        KIB..MIB => (KIB, "KiB"),
        _ => (MIB, "MiB"),
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "a size shown with at most one decimal"
    )]
    let scaled = bytes as f64 / unit as f64;
    // Round before picking decimals and unit, 1048575 B is 1.0 MiB
    let tenths = (scaled * 10.0).round() / 10.0;
    if tenths < 10.0 {
        return format!("{tenths:.1} {name}");
    }
    let whole = scaled.round();
    if unit == KIB && whole >= 1024.0 {
        return size(MIB);
    }
    format!("{whole:.0} {name}")
}

/// Duration in ms below 1 s, else seconds with 2 decimals
fn duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{}.{:02} s", ms / 1000, ms % 1000 / 10)
    }
}

/// Address as 8 hex digits
pub(crate) fn address(value: u64) -> String {
    format!("{value:#010x}")
}

/// Event feed for one watch or file with GDB reads folded
///
/// Session column shows last 8 hex digits of session id
#[derive(Debug, Default)]
pub struct Feed {
    session_column: bool,
    run: Option<Run>,
}

/// Open run of GDB block reads
#[derive(Debug)]
struct Run {
    connection: u64,
    /// Events taken, printed as is if run ends with one block
    taken: Vec<Value>,
    /// Issued block waiting for result
    pending: Option<u64>,
    first_address: u64,
    next_address: u64,
    total: u64,
    blocks: u64,
    duration_ms: u64,
    last_result_ms: Option<u64>,
}

impl Feed {
    pub fn new(session_column: bool) -> Self {
        Self {
            session_column,
            run: None,
        }
    }

    /// Fold is open, watch flushes it after quiet gap
    pub fn is_open(&self) -> bool {
        self.run.is_some()
    }

    /// Lines for one event, none while it joins open fold
    pub fn push(&mut self, method: &str, params: &Value) -> Vec<String> {
        if Notification::from_name(method) == Some(Notification::SessionOperation)
            && gdb_read(params)
        {
            let operation = params["operation"]["operation_id"].as_u64();
            match word::<OperationPhase>(&params["phase"]) {
                Some(OperationPhase::Issued) => {
                    if self.run.as_ref().is_some_and(|run| run.continues(params)) {
                        let run = self.run.as_mut().unwrap();
                        run.pending = operation;
                        run.taken.push(params.clone());
                        return Vec::new();
                    }
                    let mut lines = self.flush();
                    if let Some(run) = Run::start(params) {
                        self.run = Some(run);
                    } else {
                        lines.push(self.line(Notification::SessionOperation.name(), params));
                    }
                    return lines;
                }
                Some(OperationPhase::Result)
                    if params["error"].is_null()
                        && operation.is_some()
                        && self
                            .run
                            .as_ref()
                            .is_some_and(|run| run.pending == operation) =>
                {
                    self.run.as_mut().unwrap().complete(params);
                    return Vec::new();
                }
                Some(
                    OperationPhase::Result
                    | OperationPhase::Cancelled
                    | OperationPhase::Refused
                    | OperationPhase::Unknown(_),
                )
                | None => {}
            }
        }
        let mut lines = self.flush();
        lines.push(self.line(method, params));
        lines
    }

    /// Open fold, then stop line, session column `--------` when shown
    pub fn stopping(&mut self, params: &Value, now_ms: u64) -> Vec<String> {
        let mut lines = self.flush();
        lines.push(self.column(&Value::Null, stopping_line(params, now_ms)));
        lines
    }

    /// Open fold, then loss line, session column dashed when shown
    pub fn subscribed_again(&mut self, lost: Lost, now_ms: u64) -> Vec<String> {
        let mut lines = self.flush();
        let range = lost
            .range
            .map_or_else(String::new, |(first, last)| format!(" ({first}-{last})"));
        let line = format!(
            "-- {} watch subscribed again: {} event(s) lost{range}",
            clock(Some(now_ms)),
            lost.count
        );
        lines.push(self.column(&Value::Null, line));
        lines
    }

    /// Print open fold, two lines for two or more blocks
    ///
    /// Fewer blocks and a waiting issued block print as they were
    pub fn flush(&mut self) -> Vec<String> {
        let Some(run) = self.run.take() else {
            return Vec::new();
        };
        if run.blocks < 2 {
            return run
                .taken
                .iter()
                .map(|params| self.line(Notification::SessionOperation.name(), params))
                .collect();
        }
        let first = &run.taken[0];
        let id = op(first["operation"]["operation_id"].as_u64());
        let session = &first["session_id"];
        let issued = format!(
            "{id} {} {} read {} @{} ({} reads)",
            clock(first["time_ms"].as_u64()),
            who(&first["origin"]),
            size(run.total),
            address(run.first_address),
            run.blocks
        );
        let result = format!(
            "{id} {} hub ok {}",
            clock(run.last_result_ms),
            duration(run.duration_ms)
        );
        let mut lines = vec![self.column(session, issued), self.column(session, result)];
        if run.pending.is_some()
            && let Some(waiting) = run.taken.last()
        {
            lines.push(self.line(Notification::SessionOperation.name(), waiting));
        }
        lines
    }

    fn line(&self, method: &str, params: &Value) -> String {
        self.column(&params["session_id"], feed_line(method, params))
    }

    fn column(&self, session: &Value, line: String) -> String {
        if !self.session_column {
            return line;
        }
        let id = session.as_str().unwrap_or("");
        let tail = id.get(id.len().saturating_sub(8)..).unwrap_or("");
        let tail = if tail.len() == 8 { tail } else { "--------" };
        format!("{tail} {line}")
    }
}

impl Run {
    /// Start run, first block must name address and length
    fn start(params: &Value) -> Option<Self> {
        let summary = &params["summary"];
        let address = summary["address"].as_u64()?;
        summary["length"].as_u64()?;
        Some(Self {
            connection: params["origin"]["connection_id"].as_u64()?,
            taken: vec![params.clone()],
            pending: params["operation"]["operation_id"].as_u64(),
            first_address: address,
            next_address: address,
            total: 0,
            blocks: 0,
            duration_ms: 0,
            last_result_ms: None,
        })
    }

    /// Issued block continues run
    ///
    /// Same connection, next address, within fold gap of last result
    fn continues(&self, params: &Value) -> bool {
        let gap_ok = match (params["time_ms"].as_u64(), self.last_result_ms) {
            (Some(issued), Some(last)) => issued.saturating_sub(last) <= FOLD_GAP_MS,
            _ => true,
        };
        self.pending.is_none()
            && self.blocks > 0
            && params["origin"]["connection_id"].as_u64() == Some(self.connection)
            && params["summary"]["address"].as_u64() == Some(self.next_address)
            && params["summary"]["length"].is_u64()
            && gap_ok
    }

    /// Complete waiting block, run grows by its length
    fn complete(&mut self, result: &Value) {
        let length = self
            .taken
            .last()
            .and_then(|issued| issued["summary"]["length"].as_u64())
            .unwrap_or(0);
        self.total += length;
        self.next_address += length;
        self.blocks += 1;
        self.duration_ms += result["duration_ms"].as_u64().unwrap_or(0);
        self.last_result_ms = result["time_ms"].as_u64().or(self.last_result_ms);
        self.pending = None;
        self.taken.push(result.clone());
    }
}

/// Memory read from a GDB connection
fn gdb_read(params: &Value) -> bool {
    params["operation"]["kind"]
        .as_str()
        .and_then(Method::from_name)
        == Some(Method::DebugReadMemory)
        && gdb_kind(&params["origin"])
}

/// Origin or owner reached the hub over GDB
fn gdb_kind(origin: &Value) -> bool {
    word::<Lenient<OwnerKind>>(&origin["kind"]) == Some(Lenient::Known(OwnerKind::Gdb))
}

/// Watch session filter and last event seq received, shown or not
#[derive(Debug)]
pub struct Watched {
    only: Option<SessionId>,
    last: u64,
}

impl Watched {
    /// Count from first snapshot event seq
    pub fn new(only: Option<SessionId>, first: &SessionSnapshot) -> Self {
        Self {
            only,
            last: first.event_seq,
        }
    }

    /// Watched session, None for all
    pub fn only(&self) -> Option<SessionId> {
        self.only
    }

    /// Keep event seq, then whether filter shows event
    ///
    /// Params with no event seq keep last
    pub fn shows(&mut self, params: &Value) -> bool {
        if let Some(seq) = params["event_seq"].as_u64() {
            self.last = seq;
        }
        let Some(id) = self.only else {
            return true;
        };
        params["session_id"]
            .as_str()
            .is_none_or(|text| text == id.to_string())
    }

    /// Events lost up to new snapshot, None when watched session absent
    pub fn subscribed_again(&mut self, snapshot: &SessionSnapshot) -> Option<Lost> {
        if let Some(id) = self.only
            && !lists(snapshot, id)
        {
            return None;
        }
        // A lower seq is a hub fault on one connection, counted 0
        let count = snapshot.event_seq.saturating_sub(self.last);
        let range = (count > 0).then(|| (self.last + 1, snapshot.event_seq));
        self.last = snapshot.event_seq;
        Some(Lost { count, range })
    }
}

/// Snapshot lists the session
pub fn lists(snapshot: &SessionSnapshot, id: SessionId) -> bool {
    snapshot
        .sessions
        .iter()
        .any(|entry| entry.status.session_id == id)
}

/// Events lost across a new subscribe, hub-wide event seqs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lost {
    pub count: u64,
    /// First and last lost, inclusive, None when count is 0
    pub range: Option<(u64, u64)>,
}

impl Lost {
    /// JSON Line params, range members null when none lost
    pub fn params(&self) -> Value {
        json!({
            "lost": self.count,
            FIRST_LOST_EVENT_SEQ: self.range.map(|(first, _)| first),
            "last_lost_event_seq": self.range.map(|(_, last)| last),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
