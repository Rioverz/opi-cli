//! RTT text from a session, and stdin to its down channel

use std::io::{ErrorKind, Read};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use object::{Object, ObjectSymbol};
use opi_client::{Client, ClientError, Options};
use opi_protocol::{
    HubStateReason, MAX_MEMORY_BLOCK_BYTES, MAX_RTT_READ_BYTES, RttControlBlock, RttFrom,
    RttFromWord, RttRead, RttReadLimit, RttReadParams, RttSubscribe, RttSubscribeParams, RttText,
    RttWaitMs, RttWrite, RttWriteData, RttWriteParams, SessionId, WorkerErrorCode,
};
use opi_symbols::{Error, Symbols};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::commands::RttArgs;
use crate::end::EndSignal;
use crate::lease;
use crate::life::Connected;
use crate::out::{Batch, Out, Sent};
use crate::output::{Failure, Rendered, bad_result, connection_lost};
use crate::session::{self, Ended};
use crate::sym;

/// Longest wait of one read in ms
const RTT_READ_WAIT_MS: u32 = 1000;
/// A read answers once no new text came for this long
///
/// opi-hub adds text one drain at a time, so 1 ms answers soon after
/// the drain that brought text. Reads at opi-hub on an H743 lost no
/// bytes and kept their throughput
const RTT_READ_IDLE: NonZeroU32 = NonZeroU32::new(1).expect("1 is not zero");
/// Most replies waiting in the output queue for a read to ask idle
///
/// Past it reads wait as before, so a stalled stdout fills the queue
/// at about one reply a second
const RTT_IDLE_QUEUE_MOST: usize = 8;
/// Wait of one tick before an empty or refused write is sent again
const RTT_WRITE_RETRY_MS: u64 = 100;
/// Time without a byte taken before input gives up
const RTT_WRITE_GIVE_UP_MS: u64 = 10_000;

/// Retry wait and give-up limit of one send, tests shorten them
#[derive(Debug, Clone, Copy)]
struct Retry {
    wait: Duration,
    give_up: Duration,
}

const RETRY: Retry = Retry {
    wait: Duration::from_millis(RTT_WRITE_RETRY_MS),
    give_up: Duration::from_millis(RTT_WRITE_GIVE_UP_MS),
};

/// Read params of the run, checked once
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) wait: RttWaitMs,
    pub(crate) max_bytes: RttReadLimit,
}

impl Limits {
    pub(crate) fn new() -> Result<Self, Failure> {
        let out_of_bounds = |error: &dyn std::fmt::Display| {
            Failure::internal(format!("an RTT read limit is out of bounds: {error}"))
        };
        Ok(Self {
            wait: RttWaitMs::new(RTT_READ_WAIT_MS).map_err(|error| out_of_bounds(&error))?,
            max_bytes: RttReadLimit::new(MAX_RTT_READ_BYTES)
                .map_err(|error| out_of_bounds(&error))?,
        })
    }
}

/// Symbol of the RTT control block in a SEGGER RTT image
const CONTROL_BLOCK_SYMBOL: &str = "_SEGGER_RTT";

/// Control block from --elf or --control-block, None scans all RAM
pub(crate) fn control_block(args: &RttArgs) -> Result<Option<RttControlBlock>, Failure> {
    match (&args.elf, args.control_block) {
        (Some(elf), _) => {
            let address = elf_control_block(elf)?;
            Ok(Some(RttControlBlock::Exact { address }))
        }
        (None, Some(address)) => Ok(Some(RttControlBlock::Exact { address })),
        (None, None) => Ok(None),
    }
}

/// Control block address from the ELF, exit 2 when it has none
fn elf_control_block(elf: &Path) -> Result<u64, Failure> {
    let data = std::fs::read(elf).map_err(|source| sym::unreadable(elf, source))?;
    // Not ELF and no symbol table fail as in sym find
    Symbols::parse(&data).map_err(|error| sym::read_failure(elf, &error))?;
    let file = object::File::parse(&*data)
        .map_err(|error| sym::read_failure(elf, &Error::NotElf(Some(error.into()))))?;
    first_control_block(&file).ok_or_else(|| {
        sym::no_symbol(format!(
            "no symbol named `{CONTROL_BLOCK_SYMBOL}` in a section of {}",
            elf.display()
        ))
    })
}

// probe-rs licence MIT OR Apache-2.0 (texts in licenses/probe-rs/)
/// First control block symbol in a section, in symbol table order
///
/// Same rule as probe-rs `find_rtt_control_block_in_file`
fn first_control_block(file: &object::File<'_>) -> Option<u64> {
    file.symbols()
        .find(|symbol| {
            symbol.name().is_ok_and(|name| name == CONTROL_BLOCK_SYMBOL)
                && symbol.section_index().is_some()
        })
        .map(|symbol| symbol.address())
}

/// Run `opi rtt`, final document on exit 0
pub(crate) async fn run(
    connected: &Connected,
    options: &Options,
    args: &RttArgs,
    control_block: Option<RttControlBlock>,
    json_lines: bool,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let writer = &connected.client;
    let Some(picked) = end
        .before(session::pick(writer, args.session.session))
        .await
    else {
        return Ok(cut(None, json_lines, out).await);
    };
    let id = picked?;
    // Writer holds control, reader waits on its own connection
    let own = if args.input {
        // A cut acquire sends no release, the lease ends with the connection
        let Some(acquired) = end
            .before(lease::acquire(&writer.session(id), "nothing was sent"))
            .await
        else {
            return Ok(cut(None, json_lines, out).await);
        };
        acquired?;
        // Same key as the writer, never a dial of its own
        let endpoint = connected.found.endpoint();
        let Some(reader) = end.before(connected.dial.open(options.clone())).await else {
            return Ok(cut(Some((writer, id)), json_lines, out).await);
        };
        let reader = reader.map_err(|error| Failure::connect(endpoint, &error))?;
        Some(reader)
    } else {
        None
    };
    let reader = own.as_ref().unwrap_or(writer);
    let link = Link {
        writer,
        reader,
        id,
        name: &options.name,
        control_block,
        read_cap: options.liveness.read_timeout,
    };
    let outcome = follow(&link, args, json_lines, out, end).await;
    // Closing ends the subscription, no unsubscribe
    if let Some(own) = &own {
        own.close().await;
    }
    outcome
}

/// Connections and session of one run
struct Link<'a> {
    writer: &'a Client,
    reader: &'a Client,
    id: SessionId,
    name: &'a str,
    control_block: Option<RttControlBlock>,
    /// Read calls waiting this long with no answer end the run as a
    /// lost connection, the client own read timeout
    read_cap: Duration,
}

/// Subscribe then read and write until an end
async fn follow(
    link: &Link<'_>,
    args: &RttArgs,
    json_lines: bool,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let subscribe = link.reader.call::<RttSubscribe>(RttSubscribeParams {
        session_id: link.id,
        channel: args.channel,
        control_block: link.control_block,
    });
    let Some(subscribed) = end.before(subscribe).await else {
        let held = args.input.then_some((link.writer, link.id));
        return Ok(cut(held, json_lines, out).await);
    };
    let subscribed = subscribed.map_err(|error| Failure::client(&error))?;
    let limits = Limits::new()?;
    let mut reading = Reading {
        channel: args.channel,
        json_lines,
        out,
        from: args.from,
        lines: Lines::default(),
        flags: Flags::new(subscribed.epoch),
        lost: 0,
        waited: Duration::ZERO,
    };
    let mut held = args.input;
    let outcome = watch(link, args, &mut reading, limits, &mut held, end).await;
    // The lease ended with opi-hub, or ends with our connection
    if held && !matches!(outcome, Ok(Ended::HubStopped(_) | Ended::SessionClosed)) {
        out.send(release(link.writer, link.id).await).await;
    }
    reading.finish(outcome).await
}

/// Pin cursor, then run reads, writes and the end signal together
async fn watch(
    link: &Link<'_>,
    args: &RttArgs,
    reading: &mut Reading<'_>,
    limits: Limits,
    held: &mut bool,
    end: &mut EndSignal,
) -> Result<Ended, Failure> {
    // Fix latest before any write so a first echo is not skipped
    if args.from == RttFrom::Word(RttFromWord::Latest) {
        let first = read_once(link, reading, limits.max_bytes, RttWaitMs::default(), None);
        let Some(first) = end.before(first).await else {
            return Ok(Ended::Interrupted);
        };
        if let Some(ended) = first? {
            return Ok(ended);
        }
    }
    let chunks = args.input.then(stdin_chunks);
    let down = args.down_channel.unwrap_or(args.channel);
    let mut input_open = args.input;
    let out = reading.out;
    let json_lines = reading.json_lines;
    let reads = read_loop(link, reading, limits);
    tokio::pin!(reads);
    let writes = write_input(link, down, chunks, out);
    tokio::pin!(writes);
    loop {
        tokio::select! {
            biased;
            () = end.recv() => return Ok(Ended::Interrupted),
            // Reader left, seen by writer thread
            () = out.closed() => return Ok(Ended::StdoutClosed),
            ended = &mut reads => return ended,
            sent = &mut writes, if input_open => {
                input_open = false;
                *held = false;
                // A lost connection took the lease with it
                let lost = sent.as_ref().is_err_and(|failed| failed.lost);
                let mut notes = if lost {
                    Batch::default()
                } else {
                    release(link.writer, link.id).await
                };
                match &sent {
                    Ok(()) => notes.note("input ended; still reading"),
                    Err(failed) => input_stopped(&mut notes, &failed.failure, json_lines),
                }
                let interrupted = std::pin::pin!(end.recv());
                if out.send_or_interrupt(notes, interrupted).await == Sent::Interrupted {
                    return Ok(Ended::Interrupted);
                }
            }
        }
    }
}

/// Read until an end, session closed or stdout closed
async fn read_loop(
    link: &Link<'_>,
    reading: &mut Reading<'_>,
    limits: Limits,
) -> Result<Ended, Failure> {
    loop {
        let idle = (reading.out.waiting() <= RTT_IDLE_QUEUE_MOST).then_some(RTT_READ_IDLE);
        if let Some(ended) = read_once(link, reading, limits.max_bytes, limits.wait, idle).await? {
            return Ok(ended);
        }
    }
}

/// One read shown, an end when the run stops
///
/// A slow read is sent again from the same cursor until the cap
async fn read_once(
    link: &Link<'_>,
    reading: &mut Reading<'_>,
    max_bytes: RttReadLimit,
    wait_ms: RttWaitMs,
    idle_ms: Option<NonZeroU32>,
) -> Result<Option<Ended>, Failure> {
    let params = RttReadParams {
        session_id: link.id,
        channel: reading.channel,
        from: reading.from,
        max_bytes,
        wait_ms,
        idle_ms,
    };
    loop {
        let called = Instant::now();
        let error = match link.reader.call::<RttRead>(params.clone()).await {
            Ok(reply) => {
                reading.waited = Duration::ZERO;
                return Ok((!reading.show(&reply).await).then_some(Ended::StdoutClosed));
            }
            Err(error) => error,
        };
        // Only time inside read calls counts, a stalled stdout does not
        if matches!(error, ClientError::Timeout) {
            reading.waited += called.elapsed();
        }
        return match error {
            ClientError::Timeout if reading.waited < link.read_cap => {
                let mut note = Batch::default();
                note.note("an RTT read got no answer in time; reading again from the same byte");
                if reading.out.send(note).await {
                    continue;
                }
                Ok(Some(Ended::StdoutClosed))
            }
            error => read_ended(error, "RTT reading", link.read_cap).map(Some),
        };
    }
}

/// End of a read loop for a failed read that is not read again
///
/// `what` names the reading in the lost connection message
pub(crate) fn read_ended(
    error: ClientError,
    what: &str,
    read_cap: Duration,
) -> Result<Ended, Failure> {
    match error {
        // Either way the stream source is gone
        error
            if has_code(&error, HubStateReason::UnknownSession.as_str())
                || has_code(&error, HubStateReason::SessionDetached.as_str()) =>
        {
            Ok(Ended::SessionClosed)
        }
        ClientError::HubStopped(cause) => Ok(Ended::HubStopped(cause)),
        error @ ClientError::Transport(_) if bad_result(&error) => Err(Failure::client(&error)),
        error @ (ClientError::Transport(_) | ClientError::Closed | ClientError::Timeout) => {
            Err(Failure::reading_closed(&error, what, read_cap))
        }
        error @ (ClientError::Hub { .. }
        | ClientError::Incompatible { .. }
        | ClientError::Access(_)) => Err(Failure::client(&error)),
    }
}

/// Send stdin chunks until input ends, pending without input
async fn write_input(
    link: &Link<'_>,
    channel: u32,
    chunks: Option<mpsc::Receiver<std::io::Result<Vec<u8>>>>,
    out: &Out,
) -> Result<(), InputFailed> {
    let Some(mut chunks) = chunks else {
        return std::future::pending().await;
    };
    let mut write = async |data: &[u8]| {
        // Chunks are at most the cap so this never fails
        let data = RttWriteData::new(data.to_vec())
            .map_err(|error| ClientError::Transport(Arc::new(error)))?;
        let params = RttWriteParams {
            session_id: link.id,
            client_id: Some(link.name.to_owned()),
            channel,
            data,
        };
        let written = link.writer.call::<RttWrite>(params).await?;
        Ok::<u32, ClientError>(written.bytes_written)
    };
    while let Some(chunk) = chunks.recv().await {
        match chunk {
            Ok(bytes) => send_all(&mut write, channel, &bytes, RETRY).await?,
            Err(error) => {
                let mut note = Batch::default();
                note.note(&format!("reading stdin failed: {error}"));
                out.send(note).await;
                break;
            }
        }
    }
    Ok(())
}

/// A send that stopped the input, its connection lost or not
#[derive(Debug)]
struct InputFailed {
    failure: Failure,
    /// The lease ended with the connection, no release
    lost: bool,
}

impl From<&ClientError> for InputFailed {
    fn from(error: &ClientError) -> Self {
        Self {
            failure: Failure::changing(error),
            lost: connection_lost(error),
        }
    }
}

/// Input-stopped line under --json, else a note
fn input_stopped(batch: &mut Batch, failure: &Failure, json_lines: bool) {
    let document = json!({"method": "opi-cli.input_stopped",
        "params": {"name": failure.name(), "message": failure.message}});
    flag(batch, json_lines, &document, || {
        format!(
            "input stopped: {} ({}); still reading",
            failure.message,
            failure.name()
        )
    });
}

/// Flag as JSON Line or note
fn flag(batch: &mut Batch, json_lines: bool, document: &Value, text: impl FnOnce() -> String) {
    if json_lines {
        batch.out(format!("{document}\n"));
    } else {
        batch.note(&text());
    }
}

/// Release control, failure as note in returned batch
async fn release(writer: &Client, id: SessionId) -> Batch {
    let mut notes = Batch::default();
    if let Some(failure) = lease::release(&writer.session(id)).await {
        notes.note(&failure);
    }
    notes
}

/// Interrupted end before any read answered, control released first
pub(crate) async fn cut(
    held: Option<(&Client, SessionId)>,
    json_lines: bool,
    out: &Out,
) -> Rendered {
    let mut batch = match held {
        Some((writer, id)) => release(writer, id).await,
        None => Batch::default(),
    };
    let rendered = ended_report(&mut batch, &Ended::Interrupted, None, 0, json_lines);
    out.send(batch).await;
    rendered
}

/// End line in text mode and final document of one end
fn ended_report(
    batch: &mut Batch,
    ended: &Ended,
    next: Option<u64>,
    lost: u64,
    json_lines: bool,
) -> Rendered {
    if let Some(stop) = ended.stop_note() {
        batch.note(&stop);
    }
    if !json_lines {
        let at = next
            .map(|next| format!(" (next {next})"))
            .unwrap_or_default();
        // Stdout keeps target bytes only
        batch.err(format!("rtt ended: {}{at}\n", ended.name()));
    }
    let mut json = json!({"ended": ended.name(), "next": next, "lost": lost});
    ended.add_cause(&mut json);
    Rendered {
        json,
        human: String::new(),
    }
}

/// Stdin on its own thread, never joined so it never holds the end
fn stdin_chunks() -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel(1);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = vec![0; MAX_MEMORY_BLOCK_BYTES];
        loop {
            let chunk = match stdin.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => Ok(buffer[..count].to_vec()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => Err(error),
            };
            let failed = chunk.is_err();
            if sender.blocking_send(chunk).is_err() || failed {
                break;
            }
        }
    });
    receiver
}

/// Refusal carries this reason in its data
fn has_code(error: &ClientError, code: &str) -> bool {
    matches!(error, ClientError::Hub { data: Some(data), .. } if data.code.as_deref() == Some(code))
}

/// Send all of data and retry an empty or refused write
async fn send_all(
    mut write: impl AsyncFnMut(&[u8]) -> Result<u32, ClientError>,
    channel: u32,
    data: &[u8],
    retry: Retry,
) -> Result<(), InputFailed> {
    let mut sent = 0;
    let mut taken_at = Instant::now();
    while sent < data.len() {
        let refusal = match write(&data[sent..]).await {
            Ok(0) => None,
            // More than sent counts as all taken
            Ok(count) => {
                sent = usize::try_from(count).map_or(data.len(), |count| {
                    sent.saturating_add(count).min(data.len())
                });
                taken_at = Instant::now();
                continue;
            }
            Err(error) if has_code(&error, WorkerErrorCode::RttNotAttached.as_str()) => Some(error),
            Err(error) => return Err(InputFailed::from(&error)),
        };
        if taken_at.elapsed() >= retry.give_up {
            return Err(refusal.map_or_else(
                || InputFailed {
                    failure: Failure::rtt_down_full(channel),
                    lost: false,
                },
                |error| InputFailed::from(&error),
            ));
        }
        tokio::time::sleep(retry.wait).await;
    }
    Ok(())
}

/// Reader state that outlives the loops
struct Reading<'out> {
    channel: u32,
    json_lines: bool,
    out: &'out Out,
    /// Cursor of the next read
    from: RttFrom,
    lines: Lines,
    flags: Flags,
    /// Bytes lost over the run
    lost: u64,
    /// Time read calls waited since the last answer
    waited: Duration,
}

impl Reading<'_> {
    /// Show one reply as one batch, false when stdout closed
    ///
    /// State moves only once batch is shown, cut read changes nothing
    async fn show(&mut self, reply: &RttText) -> bool {
        let start = match self.from {
            RttFrom::Offset(from) => from.saturating_add(reply.lost),
            RttFrom::Word(_) => reply.next.saturating_sub(reply.text.len() as u64),
        };
        let channel = self.channel;
        let mut lines = self.lines.clone();
        let mut flags = self.flags.clone();
        let mut lost = self.lost;
        let mut batch = Batch::default();
        for notice in flags.observe(reply) {
            match notice {
                Notice::Epoch(epoch) => {
                    flush_line(&mut batch, &mut lines, channel);
                    self.flag(&mut batch, &json!({"channel": channel, "epoch": epoch}), || {
                        format!("the target's RTT was attached again (epoch {epoch}); its output restarts")
                    });
                }
                Notice::Lost(count) => {
                    lost = lost.saturating_add(count);
                    flush_line(&mut batch, &mut lines, channel);
                    self.flag(
                        &mut batch,
                        &json!({"channel": channel, "lost": count}),
                        || format!("{count} bytes lost on RTT channel {channel}"),
                    );
                }
                Notice::Waiting => {
                    batch.note("opi-hub is waiting for the target's RTT control block");
                }
            }
        }
        if self.json_lines {
            for (offset, text) in lines.push(start, &reply.text) {
                batch.out(line(channel, offset, &text));
            }
        } else {
            batch.out(reply.text.as_bytes());
        }
        let shown = self.out.send(batch).await;
        // Cursor names first byte not shown
        if shown {
            self.lines = lines;
            self.flags = flags;
            self.lost = lost;
            self.from = RttFrom::Offset(reply.next);
        }
        shown
    }

    /// Flag as JSON Line or note
    fn flag(&self, batch: &mut Batch, document: &Value, text: impl FnOnce() -> String) {
        flag(batch, self.json_lines, document, text);
    }

    /// End line and final document, partial line out unless stdout closed
    async fn finish(mut self, outcome: Result<Ended, Failure>) -> Result<Rendered, Failure> {
        let mut batch = Batch::default();
        if !matches!(outcome, Ok(Ended::StdoutClosed)) {
            flush_line(&mut batch, &mut self.lines, self.channel);
        }
        // No cursor before the first read answers
        let next = match self.from {
            RttFrom::Offset(next) => Some(next),
            RttFrom::Word(_) => None,
        };
        let rendered =
            outcome.map(|ended| ended_report(&mut batch, &ended, next, self.lost, self.json_lines));
        self.out.send(batch).await;
        rendered
    }
}

/// Held partial line out as its own line, at end and before flag
fn flush_line(batch: &mut Batch, lines: &mut Lines, channel: u32) {
    if let Some((offset, text)) = lines.flush() {
        batch.out(line(channel, offset, &text));
    }
}

/// One text line as a JSON Line
fn line(channel: u32, offset: u64, text: &str) -> String {
    format!(
        "{}\n",
        json!({"channel": channel, "offset": offset, "text": text})
    )
}

/// Complete lines of one channel text in JSON mode
#[derive(Debug, Default, Clone)]
struct Lines {
    /// Offset and text of a line not yet ended
    partial: Option<(u64, String)>,
}

impl Lines {
    /// Lines that text starting at offset completes, without the \n
    fn push(&mut self, offset: u64, text: &str) -> Vec<(u64, String)> {
        let mut done = Vec::new();
        let mut rest = text;
        let mut at = offset;
        while let Some(end) = rest.find('\n') {
            let (start, mut line) = self.partial.take().unwrap_or((at, String::new()));
            line.push_str(&rest[..end]);
            done.push((start, line));
            at = at.saturating_add(end as u64 + 1);
            rest = &rest[end + 1..];
        }
        if !rest.is_empty() {
            let (start, mut line) = self.partial.take().unwrap_or((at, String::new()));
            line.push_str(rest);
            self.partial = Some((start, line));
        }
        done
    }

    /// Held partial line if any, at the end and before an epoch line
    fn flush(&mut self) -> Option<(u64, String)> {
        self.partial.take()
    }
}

/// What the flags of a reply call for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notice {
    Lost(u64),
    Epoch(u64),
    Waiting,
}

/// Flags seen so far, epoch and attached
#[derive(Debug, Clone)]
struct Flags {
    epoch: u64,
    /// Attached flag of the last reply, None before one
    attached: Option<bool>,
}

impl Flags {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            attached: None,
        }
    }

    /// Notices of one reply in order Epoch, Lost, Waiting
    fn observe(&mut self, reply: &RttText) -> Vec<Notice> {
        let mut notices = Vec::new();
        if reply.epoch != self.epoch {
            self.epoch = reply.epoch;
            notices.push(Notice::Epoch(reply.epoch));
        }
        if reply.lost > 0 {
            notices.push(Notice::Lost(reply.lost));
        }
        // Waiting noted once, again only after attached
        if !reply.attached && self.attached != Some(false) {
            notices.push(Notice::Waiting);
        }
        self.attached = Some(reply.attached);
        notices
    }
}

/// Most decoded replies the fuzz driver shows
#[cfg(any(test, feature = "test-support"))]
const FUZZ_MAX_REPLIES: usize = 16;

/// First line of the RTT fuzz input
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, serde::Deserialize)]
struct FuzzSettings {
    json_lines: bool,
    from: RttFrom,
    epoch: u64,
    channel: u32,
}

#[cfg(any(test, feature = "test-support"))]
impl FuzzSettings {
    /// Reading for these settings, built as follow builds its own
    fn reading(self, out: &Out) -> Reading<'_> {
        Reading {
            channel: self.channel,
            json_lines: self.json_lines,
            out,
            from: self.from,
            lines: Lines::default(),
            flags: Flags::new(self.epoch),
            lost: 0,
            waited: Duration::ZERO,
        }
    }
}

/// Writer over two sinks that drop every byte
#[cfg(any(test, feature = "test-support"))]
fn sink_writer() -> crate::out::Writer {
    crate::out::Writer::start(Box::new(std::io::sink()), Box::new(std::io::sink()))
        .expect("the writer thread starts")
}

/// Settings and reply lines through show and finish (fuzz harness)
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn replies_for_fuzzing(bytes: &[u8]) -> crate::RttRepliesRead {
    let mut read = crate::RttRepliesRead {
        shown: 0,
        skipped: 0,
        next: None,
        lost: None,
    };
    let mut lines = bytes.split(|byte| *byte == b'\n');
    let Some(Ok(settings)) = lines.next().map(serde_json::from_slice::<FuzzSettings>) else {
        return read;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime without drivers starts");
    let writer = sink_writer();
    let out = writer.handle();
    let rendered = runtime.block_on(async {
        let mut reading = settings.reading(&out);
        let mut decoded = 0;
        for line in lines {
            if decoded == FUZZ_MAX_REPLIES {
                break;
            }
            let Ok(reply) = serde_json::from_slice::<RttText>(line) else {
                read.skipped += 1;
                continue;
            };
            decoded += 1;
            if reading.show(&reply).await {
                read.shown += 1;
            }
        }
        reading.finish(Ok(Ended::Interrupted)).await
    });
    drop(out);
    writer.finish();
    if let Ok(rendered) = rendered {
        read.next = rendered.json["next"].as_u64();
        read.lost = rendered.json["lost"].as_u64();
    }
    read
}

#[cfg(test)]
mod tests;
