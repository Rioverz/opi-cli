//! RTT text from a session, and stdin to its down channel

use std::fmt::Write as _;
use std::future::Future;
use std::io::{ErrorKind, Read};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use object::{Object, ObjectSymbol};
use opi_client::{Client, ClientError, Options};
use opi_protocol::{
    Call, HubStateReason, MAX_MEMORY_BLOCK_BYTES, MAX_RTT_READ_BYTES, Method, RttControlBlock,
    RttDownChannel, RttFrom, RttFromWord, RttRead, RttReadLimit, RttReadParams, RttSubscribe,
    RttSubscribeParams, RttSubscribed, RttText, RttUnsubscribe, RttUnsubscribeParams, RttUpChannel,
    RttWaitMs, RttWrite, RttWriteData, RttWriteParams, SessionId, WorkerErrorCode,
};
use opi_symbols::{Error, Symbols};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::commands::RttArgs;
use crate::end::EndSignal;
use crate::exit_codes::Exit;
use crate::lease;
use crate::life::Connected;
use crate::out::{Batch, Out, Sent};
use crate::output::{Failure, OwnName, Rendered, bad_result, connection_lost, one_line};
use crate::session::{self, Ended};
use crate::sym;

/// Longest wait of one read in ms
const RTT_READ_WAIT_MS: u32 = 1000;
/// Longest wait of one read in ms when several channels take turns
///
/// opi-hub answers one call of a connection at a time, so a quiet
/// channel holds the others for this long
const RTT_TURN_WAIT_MS: u32 = 50;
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
    /// Wait of one channel among several
    turn: RttWaitMs,
    pub(crate) max_bytes: RttReadLimit,
}

impl Limits {
    pub(crate) fn new() -> Result<Self, Failure> {
        let out_of_bounds = |error: &dyn std::fmt::Display| {
            Failure::internal(format!("an RTT read limit is out of bounds: {error}"))
        };
        Ok(Self {
            wait: RttWaitMs::new(RTT_READ_WAIT_MS).map_err(|error| out_of_bounds(&error))?,
            turn: RttWaitMs::new(RTT_TURN_WAIT_MS).map_err(|error| out_of_bounds(&error))?,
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
    if args.list {
        return list(writer, args, control_block, json_lines, out, end).await;
    }
    let bounds = Bounds::new(args);
    let pick = session::pick(writer, args.session.session);
    let picked = match bounds.before(end, pick).await {
        Ok(picked) => picked,
        Err(stop) => return cut_by(&stop, &bounds, None, json_lines, out).await,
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
    let outcome = follow(&link, args, bounds, json_lines, out, end).await;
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

/// End of a run, by --until or --timeout too
#[derive(Debug)]
enum Stop {
    Ended(Ended),
    TextFound,
    TimedOut,
}

impl From<Ended> for Stop {
    fn from(ended: Ended) -> Self {
        Self::Ended(ended)
    }
}

impl Stop {
    fn name(&self) -> &'static str {
        match self {
            Self::Ended(ended) => ended.name(),
            Self::TextFound => "text_found",
            Self::TimedOut => "timeout",
        }
    }
}

/// --until and --timeout of one run
#[derive(Debug, Clone, Copy, Default)]
struct Bounds<'a> {
    until: Option<&'a str>,
    found: bool,
    timeout: Option<Duration>,
    /// None without --timeout or past the clock's range
    deadline: Option<Instant>,
}

impl<'a> Bounds<'a> {
    /// The time starts now
    fn new(args: &'a RttArgs) -> Self {
        Self {
            until: args.until.as_deref(),
            found: false,
            timeout: args.timeout,
            deadline: args
                .timeout
                .and_then(|timeout| Instant::now().checked_add(timeout)),
        }
    }

    /// Resolve at the deadline, pending without one
    async fn expired(&self) {
        match self.deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    }

    /// Output of the step, the stop when a signal or the deadline comes first
    async fn before<F: Future>(&self, end: &mut EndSignal, step: F) -> Result<F::Output, Stop> {
        tokio::select! {
            biased;
            output = end.before(step) => output.ok_or(Stop::Ended(Ended::Interrupted)),
            () = self.expired() => Err(Stop::TimedOut),
        }
    }

    /// Adds the members of the flags given to a final document
    fn add_to(&self, stop: &Stop, document: &mut Value) {
        if let Some(text) = self.until {
            document["until"] = json!({"text": text, "found": self.found});
        }
        if self.until.is_some() || self.timeout.is_some() {
            document["timed_out"] = json!(matches!(stop, Stop::TimedOut));
        }
    }

    /// Failure when the run ended with the --until text not seen
    ///
    /// Exit 0 when the user or the stdout reader stopped it
    fn verdict(&self, stop: &Stop, rendered: Rendered) -> Result<Rendered, Failure> {
        let Some(text) = self.until.filter(|_| !self.found) else {
            return Ok(rendered);
        };
        let mut not_seen = format!("{text} not seen");
        let (exit, name) = match stop {
            Stop::TimedOut => {
                if let Some(timeout) = self.timeout {
                    // Write to String cannot fail
                    let _ = write!(not_seen, " in {} s", timeout.as_secs_f64());
                }
                (Exit::Timeout, OwnName::Timeout)
            }
            // Same exits as opi semihosting
            Stop::Ended(Ended::SessionClosed) => (Exit::Uncertain, OwnName::SessionClosed),
            Stop::Ended(Ended::HubStopped(_)) => (Exit::Hub, OwnName::HubStopped),
            Stop::TextFound | Stop::Ended(Ended::Interrupted | Ended::StdoutClosed) => {
                return Ok(rendered);
            }
        };
        Err(Failure::rtt_not_seen(exit, name, &not_seen, rendered.json))
    }
}

/// Subscribe then read and write until an end
async fn follow(
    link: &Link<'_>,
    args: &RttArgs,
    bounds: Bounds<'_>,
    json_lines: bool,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let subscribed = match bounds.before(end, subscribe(link, &channels(args))).await {
        Ok(subscribed) => subscribed,
        Err(stop) => {
            let held = args.input.then_some((link.writer, link.id));
            return cut_by(&stop, &bounds, held, json_lines, out).await;
        }
    };
    let subscribed = subscribed?;
    let limits = Limits::new()?;
    let several = subscribed.len() > 1;
    let mut readings = Readings {
        channels: subscribed
            .iter()
            .map(|subscribed| Reading {
                channel: subscribed.channel,
                raw: args.raw,
                prefix: if several {
                    prefix(subscribed)
                } else {
                    String::new()
                },
                json_lines,
                out,
                from: args.from,
                lines: Lines::default(),
                flags: Flags::default(),
                search: bounds.until.map(|text| Search::new(text, subscribed.epoch)),
                lost: 0,
            })
            .collect(),
        json_lines,
        out,
        bounds,
        waited: Duration::ZERO,
    };
    let mut held = args.input;
    let outcome = match watch(link, args, &mut readings, limits, &mut held, end).await {
        // The deadline cut only the wait for the end of the line
        Ok(Stop::TimedOut) if readings.found() => Ok(Stop::TextFound),
        outcome => outcome,
    };
    // The lease ended with opi-hub, or ends with our connection
    if held
        && !matches!(
            outcome,
            Ok(Stop::Ended(Ended::HubStopped(_) | Ended::SessionClosed))
        )
    {
        out.send(release(link.writer, link.id).await).await;
    }
    readings.finish(outcome).await
}

/// Channels to read, each once and in the order given
pub(crate) fn channels(args: &RttArgs) -> Vec<u32> {
    let mut channels = Vec::new();
    for channel in &args.channel {
        if !channels.contains(channel) {
            channels.push(*channel);
        }
    }
    channels
}

/// First channel given, 0 without one
fn first_channel(args: &RttArgs) -> u32 {
    args.channel.first().copied().unwrap_or_default()
}

/// Refuse --input with several channels and no --down-channel
pub(crate) fn check_down_channel(args: &RttArgs) -> Result<(), Failure> {
    if args.input && args.down_channel.is_none() && channels(args).len() > 1 {
        return Err(Failure::usage(
            "--input with several --channel needs --down-channel",
        ));
    }
    Ok(())
}

/// Subscribe each channel, a refused one ends the others too
async fn subscribe(link: &Link<'_>, channels: &[u32]) -> Result<Vec<RttSubscribed>, Failure> {
    let mut subscribed: Vec<RttSubscribed> = Vec::new();
    for &channel in channels {
        let params = RttSubscribeParams {
            session_id: link.id,
            channel,
            control_block: link.control_block,
        };
        match link.reader.call::<RttSubscribe>(params).await {
            Ok(reply) => subscribed.push(reply),
            Err(error) => {
                if matches!(error, ClientError::Hub { .. }) {
                    for held in &subscribed {
                        unsubscribe(link.reader, link.id, held.channel).await;
                    }
                }
                let mut failure = Failure::client(&error);
                if channels.len() > 1 {
                    failure.message = format!("RTT channel {channel}: {}", failure.message);
                }
                return Err(failure);
            }
        }
    }
    Ok(subscribed)
}

/// End a subscription, on a failure it ends with the connection
async fn unsubscribe(client: &Client, session_id: SessionId, channel: u32) {
    let params = RttUnsubscribeParams {
        session_id,
        channel,
    };
    let _ = client.call::<RttUnsubscribe>(params).await;
}

/// Start of each line of one channel among several
fn prefix(subscribed: &RttSubscribed) -> String {
    let number = subscribed.channel;
    let mut listed = subscribed.channels.iter();
    match listed
        .find(|up| up.number == number)
        .and_then(|up| up.name.as_deref())
    {
        Some(name) => format!("[{number} {}] ", one_line(name)),
        None => format!("[{number}] "),
    }
}

/// `rtt.subscribe` read for its channel lists
struct ListChannels;

impl Call for ListChannels {
    const METHOD: Method = Method::RttSubscribe;
    type Params = RttSubscribeParams;
    type Result = ChannelLists;
}

/// Channel lists of the target
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct ChannelLists {
    channels: Vec<RttUpChannel>,
    /// None from an opi-hub that does not report them
    down_channels: Option<Vec<RttDownChannel>>,
}

impl ChannelLists {
    fn human(&self) -> String {
        let up = self.channels.iter().map(|up| {
            let word = json!(up.mode);
            let mode = format!(", mode {}", word.as_str().unwrap_or("unknown"));
            channel_line(up.number, up.name.as_deref(), up.size, &mode)
        });
        let down = self.down_channels.as_ref().map(|down| {
            let lines = down
                .iter()
                .map(|down| channel_line(down.number, down.name.as_deref(), down.size, ""));
            listed(lines)
        });
        format!(
            "Up channels:\n{}\nDown channels:\n{}\n",
            listed(up),
            down.unwrap_or_else(|| "  not reported by this opi-hub".to_owned())
        )
    }
}

/// One channel of the list
fn channel_line(number: u32, name: Option<&str>, size: u32, more: &str) -> String {
    let name = name
        .map(|name| format!("{} ", one_line(name)))
        .unwrap_or_default();
    format!("  {number}: {name}(buffer size {size}{more})")
}

/// Lines of one list, None. for an empty one
fn listed(lines: impl Iterator<Item = String>) -> String {
    let lines: Vec<String> = lines.collect();
    if lines.is_empty() {
        "  None.".to_owned()
    } else {
        lines.join("\n")
    }
}

/// The target's channel lists, subscribed only to get them
async fn list(
    client: &Client,
    args: &RttArgs,
    control_block: Option<RttControlBlock>,
    json_lines: bool,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let lists = async {
        let session_id = session::pick(client, args.session.session).await?;
        let channel = first_channel(args);
        let params = RttSubscribeParams {
            session_id,
            channel,
            control_block,
        };
        let lists = client
            .call::<ListChannels>(params)
            .await
            .map_err(|error| list_refused(&error))?;
        unsubscribe(client, session_id, channel).await;
        Ok(lists)
    };
    let Some(lists) = end.before(lists).await else {
        return Ok(cut(None, json_lines, out).await);
    };
    lists.map(|lists: ChannelLists| Rendered {
        json: json!(lists),
        human: lists.human(),
    })
}

/// Failed list, with the next step when its channel is missing
fn list_refused(error: &ClientError) -> Failure {
    let mut failure = Failure::client(error);
    if has_code(error, WorkerErrorCode::RttChannelMissing.as_str()) {
        failure.message = format!(
            "{}; pass --channel with a channel the firmware has",
            failure.message.trim_end_matches('.')
        );
    }
    failure
}

/// Pin cursors, then run reads, writes and the end signal together
async fn watch(
    link: &Link<'_>,
    args: &RttArgs,
    readings: &mut Readings<'_>,
    limits: Limits,
    held: &mut bool,
    end: &mut EndSignal,
) -> Result<Stop, Failure> {
    let Readings {
        channels,
        json_lines,
        out,
        bounds,
        waited,
    } = readings;
    let (json_lines, out, bounds) = (*json_lines, *out, *bounds);
    // Fix latest before any write so a first echo is not skipped
    if args.from == RttFrom::Word(RttFromWord::Latest) {
        for reading in channels.iter_mut() {
            let wait = RttWaitMs::default();
            let first = read_once(link, reading, waited, limits.max_bytes, wait, None);
            match bounds.before(end, first).await {
                Ok(first) => {
                    if let Some(stop) = first? {
                        return Ok(stop);
                    }
                }
                Err(stop) => return Ok(stop),
            }
        }
    }
    let chunks = args.input.then(stdin_chunks);
    let down = args.down_channel.unwrap_or_else(|| first_channel(args));
    let mut input_open = args.input;
    let reads = read_loop(link, channels, waited, limits);
    tokio::pin!(reads);
    let writes = write_input(link, down, chunks, out);
    tokio::pin!(writes);
    loop {
        tokio::select! {
            biased;
            () = end.recv() => return Ok(Ended::Interrupted.into()),
            // Reader left, seen by writer thread
            () = out.closed() => return Ok(Ended::StdoutClosed.into()),
            stop = &mut reads => return stop,
            () = bounds.expired() => return Ok(Stop::TimedOut),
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
                    return Ok(Ended::Interrupted.into());
                }
            }
        }
    }
}

/// Read the channels in turn until an end, text found, session closed or
/// stdout closed
async fn read_loop(
    link: &Link<'_>,
    channels: &mut [Reading<'_>],
    waited: &mut Duration,
    limits: Limits,
) -> Result<Stop, Failure> {
    let several = channels.len() > 1;
    loop {
        for reading in channels.iter_mut() {
            let idle = (reading.out.waiting() <= RTT_IDLE_QUEUE_MOST).then_some(RTT_READ_IDLE);
            // A found line gets the full wait for its end
            let wait = if several && idle.is_some() && !reading.line_open() {
                limits.turn
            } else {
                limits.wait
            };
            let read = read_once(link, reading, waited, limits.max_bytes, wait, idle);
            if let Some(stop) = read.await? {
                return Ok(stop);
            }
        }
    }
}

/// One read shown, an end when the run stops
///
/// A slow read is sent again from the same cursor until the cap
async fn read_once(
    link: &Link<'_>,
    reading: &mut Reading<'_>,
    waited: &mut Duration,
    max_bytes: RttReadLimit,
    wait_ms: RttWaitMs,
    idle_ms: Option<NonZeroU32>,
) -> Result<Option<Stop>, Failure> {
    let params = RttReadParams {
        session_id: link.id,
        channel: reading.channel,
        from: reading.from,
        max_bytes,
        wait_ms,
        idle_ms,
        raw: reading.raw,
    };
    loop {
        let called = Instant::now();
        let error = match link.reader.call::<RttRead>(params.clone()).await {
            Ok(reply) => {
                *waited = Duration::ZERO;
                if reading.raw && reply.data.is_none() {
                    return Err(Failure::internal(
                        "opi-hub answered a raw RTT read without the bytes".to_owned(),
                    ));
                }
                if !reading.show(&reply).await {
                    return Ok(Some(Ended::StdoutClosed.into()));
                }
                return Ok(reading.text_shown().then_some(Stop::TextFound));
            }
            Err(error) => error,
        };
        // Only time inside read calls counts, a stalled stdout does not
        if matches!(error, ClientError::Timeout) {
            *waited += called.elapsed();
        }
        return match error {
            ClientError::Timeout if *waited < link.read_cap => {
                let mut note = Batch::default();
                note.note("an RTT read got no answer in time; reading again from the same byte");
                if reading.out.send(note).await {
                    continue;
                }
                Ok(Some(Ended::StdoutClosed.into()))
            }
            error => {
                read_ended(error, "RTT reading", link.read_cap).map(|ended| Some(ended.into()))
            }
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
    let stop = Stop::Ended(Ended::Interrupted);
    cut_report(&stop, &Bounds::default(), held, json_lines, out).await
}

/// End by a signal or the deadline before any read answered, and its exit
async fn cut_by(
    stop: &Stop,
    bounds: &Bounds<'_>,
    held: Option<(&Client, SessionId)>,
    json_lines: bool,
    out: &Out,
) -> Result<Rendered, Failure> {
    let rendered = cut_report(stop, bounds, held, json_lines, out).await;
    bounds.verdict(stop, rendered)
}

/// Control released, then the end line and final document
async fn cut_report(
    stop: &Stop,
    bounds: &Bounds<'_>,
    held: Option<(&Client, SessionId)>,
    json_lines: bool,
    out: &Out,
) -> Rendered {
    let mut batch = match held {
        Some((writer, id)) => release(writer, id).await,
        None => Batch::default(),
    };
    let rendered = ended_report(&mut batch, stop, bounds, &[], json_lines);
    out.send(batch).await;
    rendered
}

/// End line in text mode and final document of one end
fn ended_report(
    batch: &mut Batch,
    stop: &Stop,
    bounds: &Bounds<'_>,
    cursors: &[Cursor],
    json_lines: bool,
) -> Rendered {
    // One cursor only for one channel, several name theirs
    let next = match cursors {
        [only] => only.next,
        _ => None,
    };
    let several = cursors.len() > 1;
    let ended = match stop {
        Stop::Ended(ended) => Some(ended),
        Stop::TextFound | Stop::TimedOut => None,
    };
    if let Some(note) = ended.and_then(Ended::stop_note) {
        batch.note(&note);
    }
    if !json_lines {
        let at: Vec<String> = cursors
            .iter()
            .filter_map(|cursor| {
                let next = cursor.next?;
                Some(if several {
                    format!("channel {} next {next}", cursor.channel)
                } else {
                    format!("next {next}")
                })
            })
            .collect();
        let at = if at.is_empty() {
            String::new()
        } else {
            format!(" ({})", at.join(", "))
        };
        let not_seen = bounds
            .until
            .filter(|_| !bounds.found)
            .map(|text| format!("; {} not seen", one_line(text)))
            .unwrap_or_default();
        // Stdout keeps target bytes only
        batch.err(format!("rtt ended: {}{at}{not_seen}\n", stop.name()));
    }
    let lost = cursors
        .iter()
        .fold(0_u64, |lost, cursor| lost.saturating_add(cursor.lost));
    let mut json = json!({"ended": stop.name(), "next": next, "lost": lost});
    if several {
        json["channels"] = json!(cursors);
    }
    if let Some(ended) = ended {
        ended.add_cause(&mut json);
    }
    bounds.add_to(stop, &mut json);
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

/// Channels of one run and what they share
struct Readings<'out> {
    channels: Vec<Reading<'out>>,
    json_lines: bool,
    out: &'out Out,
    bounds: Bounds<'out>,
    /// Time read calls waited since the last answer
    waited: Duration,
}

impl Readings<'_> {
    /// The --until text was seen on a channel
    fn found(&self) -> bool {
        let mut searches = self.channels.iter().filter_map(|read| read.search.as_ref());
        searches.any(Search::found)
    }

    /// End line and final document, partial lines out unless stdout closed
    async fn finish(mut self, outcome: Result<Stop, Failure>) -> Result<Rendered, Failure> {
        let mut batch = Batch::default();
        if !matches!(outcome, Ok(Stop::Ended(Ended::StdoutClosed))) {
            for reading in &mut self.channels {
                reading.flush_line(&mut batch);
            }
        }
        let outcome = match (outcome, self.out.unwritable()) {
            (Ok(Stop::Ended(Ended::StdoutClosed)), Some(failure)) => Err(failure),
            (outcome, _) => outcome,
        };
        let bounds = Bounds {
            found: self.found(),
            ..self.bounds
        };
        let cursors: Vec<Cursor> = self.channels.iter().map(Reading::cursor).collect();
        let rendered = outcome.and_then(|stop| {
            let rendered = ended_report(&mut batch, &stop, &bounds, &cursors, self.json_lines);
            bounds.verdict(&stop, rendered)
        });
        self.out.send(batch).await;
        rendered
    }
}

/// Where the reading of one channel ended
#[derive(Debug, serde::Serialize)]
struct Cursor {
    channel: u32,
    /// None before the first read answers
    next: Option<u64>,
    lost: u64,
}

/// Reader state of one channel that outlives the loops
struct Reading<'out> {
    channel: u32,
    /// Ask for the bytes as they came
    raw: bool,
    /// Start of each line, empty when only one channel is read
    prefix: String,
    json_lines: bool,
    out: &'out Out,
    /// Cursor of the next read
    from: RttFrom,
    lines: Lines,
    flags: Flags,
    /// Search for the --until text, None without one
    search: Option<Search>,
    /// Bytes lost over the run
    lost: u64,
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
        let (channel, prefix) = (self.channel, &self.prefix);
        let mut lines = self.lines.clone();
        let mut flags = self.flags.clone();
        let mut search = self.search.clone();
        let mut lost = self.lost;
        let mut batch = Batch::default();
        let notices = flags.observe(reply);
        let gap = notices.iter().any(|notice| *notice != Notice::Waiting);
        let shown_bytes = search
            .as_mut()
            .map_or(reply.text.len(), |search| search.add(reply, gap));
        let (text, rest) = reply.text.split_at(shown_bytes);
        for notice in notices {
            match notice {
                Notice::Epoch(epoch) => {
                    self.lines_out(&mut batch, lines.flush());
                    self.flag(
                        &mut batch,
                        &json!({"channel": channel, "epoch": epoch}),
                        || format!("{prefix}RTT reading started again (epoch {epoch})"),
                    );
                }
                Notice::Lost(count) => {
                    lost = lost.saturating_add(count);
                    self.lines_out(&mut batch, lines.flush());
                    self.flag(
                        &mut batch,
                        &json!({"channel": channel, "lost": count}),
                        || format!("{count} bytes lost on RTT channel {channel}"),
                    );
                }
                Notice::Waiting => {
                    batch.note(&format!(
                        "{prefix}opi-hub is waiting for the target's RTT control block"
                    ));
                }
            }
        }
        if self.json_lines || !prefix.is_empty() {
            self.lines_out(&mut batch, lines.push(start, text));
        } else {
            // data is there only for --raw
            batch.out(reply.data.as_deref().unwrap_or(text.as_bytes()));
        }
        let shown = self.out.send(batch).await;
        // Cursor names first byte not shown
        if shown {
            self.lines = lines;
            self.flags = flags;
            self.search = search;
            self.lost = lost;
            self.from = RttFrom::Offset(reply.next.saturating_sub(rest.len() as u64));
        }
        shown
    }

    /// The --until text and the rest of its line are shown
    fn text_shown(&self) -> bool {
        self.search
            .as_ref()
            .is_some_and(|search| matches!(search.seek, Seek::Done))
    }

    /// The --until text is shown, the end of its line not yet
    fn line_open(&self) -> bool {
        self.search
            .as_ref()
            .is_some_and(|search| matches!(search.seek, Seek::LineOpen))
    }

    /// Whole lines out, as JSON Lines or with the channel in front
    fn lines_out(&self, batch: &mut Batch, lines: impl IntoIterator<Item = (u64, String)>) {
        for (offset, text) in lines {
            batch.out(if self.json_lines {
                line(self.channel, offset, &text)
            } else {
                format!("{}{text}\n", self.prefix)
            });
        }
    }

    /// Held partial line out as its own line
    fn flush_line(&mut self, batch: &mut Batch) {
        let partial = self.lines.flush();
        self.lines_out(batch, partial);
    }

    fn cursor(&self) -> Cursor {
        Cursor {
            channel: self.channel,
            next: match self.from {
                RttFrom::Offset(next) => Some(next),
                RttFrom::Word(_) => None,
            },
            lost: self.lost,
        }
    }

    /// Flag as JSON Line or note
    fn flag(&self, batch: &mut Batch, document: &Value, text: impl FnOnce() -> String) {
        flag(batch, self.json_lines, document, text);
    }
}

/// One text line as a JSON Line
fn line(channel: u32, offset: u64, text: &str) -> String {
    format!(
        "{}\n",
        json!({"channel": channel, "offset": offset, "text": text})
    )
}

/// Search for the --until text in one channel
#[derive(Debug, Clone)]
struct Search {
    text: String,
    /// Lowest epoch searched, older text is only shown
    floor: u64,
    seek: Seek,
}

#[derive(Debug, Clone)]
enum Seek {
    /// Not found, the newest text that can start a match
    Tail(String),
    /// Found, its line has not ended yet
    LineOpen,
    /// Found, and nothing more to show
    Done,
}

impl Search {
    fn new(text: &str, floor: u64) -> Self {
        Self {
            text: text.to_owned(),
            floor,
            seek: Seek::Tail(String::new()),
        }
    }

    fn found(&self) -> bool {
        !matches!(self.seek, Seek::Tail(_))
    }

    /// Bytes of a reply text to show, all or up to the end of the found line
    ///
    /// A match and its line never span a gap, an epoch or lost bytes. A
    /// reply with no text ends a line the target left open
    fn add(&mut self, reply: &RttText, gap: bool) -> usize {
        let (epoch, reply) = (reply.epoch, reply.text.as_str());
        if epoch < self.floor {
            return reply.len();
        }
        let line_from = match &mut self.seek {
            Seek::Tail(tail) => {
                if gap {
                    tail.clear();
                }
                let held = tail.len();
                tail.push_str(reply);
                let Some(at) = tail.find(&self.text) else {
                    let mut start = tail.len().saturating_sub(self.text.len() - 1);
                    while !tail.is_char_boundary(start) {
                        start += 1;
                    }
                    tail.drain(..start);
                    return reply.len();
                };
                // Last byte of the match, always in this reply as the tail is
                // shorter than the text. It can be the newline itself
                at + self.text.len() - 1 - held
            }
            Seek::LineOpen if !gap && !reply.is_empty() => 0,
            Seek::LineOpen | Seek::Done => {
                self.seek = Seek::Done;
                return 0;
            }
        };
        if let Some(end) = reply.bytes().skip(line_from).position(|byte| byte == b'\n') {
            self.seek = Seek::Done;
            line_from + end + 1
        } else {
            self.seek = Seek::LineOpen;
            reply.len()
        }
    }
}

/// Complete lines of one channel text, for JSON Lines or a prefix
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
#[derive(Debug, Default, Clone)]
struct Flags {
    /// Newest epoch of a reply, None before one
    epoch: Option<u64>,
    /// Attached flag of the last reply, None before one
    attached: Option<bool>,
}

impl Flags {
    /// Notices of one reply in order Epoch, Lost, Waiting
    ///
    /// First reply sets the epoch, kept text can be older than the subscribe
    fn observe(&mut self, reply: &RttText) -> Vec<Notice> {
        let mut notices = Vec::new();
        if self.epoch.is_some_and(|epoch| reply.epoch > epoch) {
            notices.push(Notice::Epoch(reply.epoch));
        }
        // An old split character can come after an empty newer reply
        self.epoch = self.epoch.max(Some(reply.epoch));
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
    channel: u32,
}

#[cfg(any(test, feature = "test-support"))]
impl FuzzSettings {
    /// Reading for these settings, built as follow builds its own
    fn reading(self, out: &Out) -> Reading<'_> {
        Reading {
            channel: self.channel,
            raw: false,
            prefix: String::new(),
            json_lines: self.json_lines,
            out,
            from: self.from,
            lines: Lines::default(),
            flags: Flags::default(),
            search: None,
            lost: 0,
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
        let readings = Readings {
            json_lines: reading.json_lines,
            channels: vec![reading],
            out: &out,
            bounds: Bounds::default(),
            waited: Duration::ZERO,
        };
        readings.finish(Ok(Ended::Interrupted.into())).await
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
