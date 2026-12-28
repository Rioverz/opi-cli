//! Session attach, list, status, capabilities, detach and watch

use std::fmt::Write as _;
use std::ops::ControlFlow;
use std::time::{Duration, SystemTime};

use opi_client::{Client, ClientError, Event, Events, Options};
use opi_protocol::{
    Capabilities, ControlOwner, DetectionWord, ErrorAction, ErrorCode, HubStopCause, Lenient,
    ProbeIdentity, ProbeList, RpcErrorData, RunState, SessionId, SessionList, SessionSnapshot,
    SessionStatus, TargetTransport, WorkerErrorCode, probes_named,
};
use serde_json::{Value, json};

use crate::SESSION_VARIABLE;
use crate::commands::{AttachArgs, TransportArg};
use crate::confirm::ask_line;
use crate::end::EndSignal;
use crate::feed::{
    FIRST_LOST_EVENT_SEQ, FOLD_GAP_MS, Feed, Watched, lists, progress_text, recovered_text,
    stopping_text,
};
use crate::lease::note;
use crate::out::{Batch, Out, Sent};
use crate::output::{Failure, Rendered, encoded_text, text, text_table};
use crate::remember::{Picking, REMEMBERED, warn};

/// Attach session, stays open after opi-cli exits
///
///   named: the session variable, for a line when it names another session
pub async fn attach(
    client: &Client,
    args: &AttachArgs,
    picking: &Picking,
    named: Option<&str>,
) -> Result<Rendered, Failure> {
    let (probe, target) = (args.probe.as_deref(), args.target.as_deref());
    let selector = probe_selector(client, probe, picking).await?;
    let transport = wire_transport(args.transport);
    let (under_reset, speed) = (args.under_reset, args.speed);
    let attached = if args.semihosting {
        client
            .attach_semihosting(&selector, target, transport, under_reset, speed)
            .await
    } else {
        client
            .attach(&selector, target, transport, under_reset, speed)
            .await
    };
    let result = match attached {
        Ok((_, result)) => result,
        Err(error) => {
            let mut failure = Failure::changing(&error);
            if let Some(hint) = attach_hint(target, &error) {
                // The hub's message may end in a full stop
                failure.message = format!("{}{hint}", failure.message.trim_end_matches('.'));
            }
            // Name session already on probe
            if failure.code.is_some()
                && let Ok(sessions) = list_sessions(client).await
                && let Some(open) = sessions.iter().find(|session| {
                    session
                        .probe
                        .as_ref()
                        .is_some_and(|probe| probe.selector == selector)
                })
            {
                // String write cannot fail
                let _ = write!(
                    failure.message,
                    "; {selector} already has session {}: {}",
                    open.session_id,
                    describe(open)
                );
            }
            return Err(failure);
        }
    };
    Ok(Rendered {
        json: Failure::encode(&result)?,
        human: attached_text(&result.status) + &variable_line(named, result.status.session_id),
    })
}

/// Line when the session variable names another session, else empty
fn variable_line(named: Option<&str>, attached: SessionId) -> String {
    match named.map(str::trim).filter(|named| !named.is_empty()) {
        Some(named) if named != attached.to_string() => format!(
            "{SESSION_VARIABLE} is still {named}: commands without --session use that value, \
             not this session\n"
        ),
        _ => String::new(),
    }
}

/// Attach human output, target identity warning by its wire word
pub(crate) fn attached_text(status: &SessionStatus) -> String {
    let mut out = format!(
        "attached session {}: {}\n",
        status.session_id,
        describe(status)
    );
    if let Some(khz) = status.speed_khz {
        // String write cannot fail
        let _ = writeln!(out, "probe clock: {khz} kHz");
    }
    if let Some(target) = &status.target {
        let wire = encoded_text(&target.transport);
        // String write cannot fail
        let _ = writeln!(out, "transport: {wire}");
    }
    if let Some(warning) = status
        .target
        .as_ref()
        .and_then(|target| target.identity_warning.as_ref())
    {
        let word = encoded_text(warning);
        // String write cannot fail
        let _ = writeln!(out, "identity warning: {word}");
    }
    out.push_str("it stays open after opi-cli exits; `opi session detach` closes it\n");
    // String write cannot fail
    let _ = writeln!(
        out,
        "to make it the default in this terminal, set {SESSION_VARIABLE}={}",
        status.session_id
    );
    out
}

/// Contract transport, none when flag absent
pub(crate) fn wire_transport(transport: Option<TransportArg>) -> Option<TargetTransport> {
    transport.map(|transport| match transport {
        TransportArg::Swd => TargetTransport::Swd,
        TransportArg::Jtag => TargetTransport::Jtag,
        TransportArg::Cjtag => TargetTransport::Cjtag,
        TransportArg::CjtagShort => TargetTransport::CjtagShort,
    })
}

/// List hub probes, choose by probe flag, remembered probe or number
pub(crate) async fn probe_selector(
    client: &Client,
    flag: Option<&str>,
    picking: &Picking,
) -> Result<String, Failure> {
    let probes = client
        .call::<ProbeList>(())
        .await
        .map_err(|error| Failure::client(&error))?
        .probes;
    // Read file only when it can decide
    let remembered = if flag == Some(REMEMBERED) || (flag.is_none() && probes.len() > 1) {
        picking.remembered().unwrap_or_else(|error| {
            warn(&error);
            None
        })
    } else {
        None
    };
    let chosen = match choose(&probes, flag, remembered.as_deref(), picking.terminal)? {
        Choice::Named(probe) => {
            remember(picking, probe);
            probe
        }
        Choice::Remembered(probe) => {
            note(&format!(
                "using the remembered probe {}; --probe picks another",
                candidates([probe]).concat()
            ));
            probe
        }
        Choice::Only(probe) => probe,
        Choice::Several(_) if picking.terminal => {
            let question = number_question(&probes);
            let answer = tokio::task::spawn_blocking(move || {
                ask_line(
                    &mut std::io::stdin().lock(),
                    &mut std::io::stderr(),
                    &question,
                )
            })
            .await
            .map_err(|_| Failure::probe_needed(&candidates(&probes)))?;
            pick_number(picking, &probes, answer)?
        }
        Choice::Several(hint) => {
            if let Some(probe) = hint {
                note(&format!(
                    "the remembered probe is {}; --probe {REMEMBERED} uses it",
                    probe.selector
                ));
            }
            return Err(Failure::probe_needed(&candidates(&probes)));
        }
    };
    Ok(chosen.selector.clone())
}

fn remember(picking: &Picking, probe: &ProbeIdentity) {
    if let Err(error) = picking.remember(probe) {
        warn(&error);
    }
}

/// Pick outcome before any question
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Choice<'a> {
    /// Probe flag matched it, remembered
    Named(&'a ProbeIdentity),
    /// Remembered serial matched it, file unchanged
    Remembered(&'a ProbeIdentity),
    /// Only listed probe, file unchanged
    Only(&'a ProbeIdentity),
    /// Several listed and none chosen, remembered one listed but not used
    Several(Option<&'a ProbeIdentity>),
}

/// Choose probe by flag, else remembered serial, else only listed one
///
///   remembered: serial in remembered probe file
///   terminal:   stdin terminal and no JSON flag
pub(crate) fn choose<'a>(
    probes: &'a [ProbeIdentity],
    flag: Option<&str>,
    remembered: Option<&str>,
    terminal: bool,
) -> Result<Choice<'a>, Failure> {
    // Serial only, never selector
    let by_serial = remembered.and_then(|serial| {
        match probes
            .iter()
            .filter(|probe| probe.serial.as_deref() == Some(serial))
            .collect::<Vec<_>>()
            .as_slice()
        {
            [only] => Some(*only),
            _ => None,
        }
    });
    match flag {
        // Exact name wins over flag word
        Some(wanted) if wanted == REMEMBERED && probes_named(wanted, probes).is_empty() => {
            by_serial
                .map(Choice::Remembered)
                .ok_or_else(|| Failure::unknown_probe(wanted, &candidates(probes)))
        }
        Some(_) => choose_probe(probes, flag).map(Choice::Named),
        None => match probes {
            [] => Err(Failure::no_probe()),
            [only] => Ok(Choice::Only(only)),
            _ => Ok(match by_serial {
                Some(probe) if terminal => Choice::Remembered(probe),
                hint => Choice::Several(hint),
            }),
        },
    }
}

/// Listed probes numbered from 1 and the number question
pub(crate) fn number_question(probes: &[ProbeIdentity]) -> String {
    let listed = candidates(probes);
    let mut question = format!("{} probes are listed:\n", listed.len());
    for (number, candidate) in (1..).zip(&listed) {
        // String write cannot fail
        let _ = writeln!(question, "  {number}. {candidate}");
    }
    let _ = write!(question, "Pick a probe (1-{}): ", listed.len());
    question
}

/// Probe picked by one number answer and remembered, no retry
///
///   answer: line read after number question
///   return: picked probe, any other answer is probe needed
pub(crate) fn pick_number<'a>(
    picking: &Picking,
    probes: &'a [ProbeIdentity],
    answer: std::io::Result<String>,
) -> Result<&'a ProbeIdentity, Failure> {
    let probe = answer
        .ok()
        .and_then(|line| line.trim().parse::<usize>().ok())
        .and_then(|number| probes.get(number.checked_sub(1)?))
        .ok_or_else(|| Failure::probe_needed(&candidates(probes)))?;
    remember(picking, probe);
    Ok(probe)
}

/// Choose probe, the only listed one or the named one
///
/// Exact selector wins, then exact serial, then unique kind or prefix
/// Kind and prefix ignore case, several matches never guessed
pub fn choose_probe<'a>(
    probes: &'a [ProbeIdentity],
    flag: Option<&str>,
) -> Result<&'a ProbeIdentity, Failure> {
    if let Some(wanted) = flag {
        match probes_named(wanted, probes).as_slice() {
            [] => {}
            [only] => return Ok(only),
            several => {
                return Err(Failure::ambiguous_probe(
                    wanted,
                    &candidates(several.iter().copied()),
                ));
            }
        }
        let by_kind = |probe: &&ProbeIdentity| {
            kind(probe).is_some_and(|kind| kind.eq_ignore_ascii_case(wanted))
        };
        let by_prefix = |probe: &&ProbeIdentity| {
            probe.serial.as_deref().is_some_and(|serial| {
                serial
                    .get(..wanted.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(wanted))
            })
        };
        // Empty name matches no kind or prefix
        if !wanted.is_empty() {
            for matches in [
                probes.iter().filter(by_kind).collect::<Vec<_>>(),
                probes.iter().filter(by_prefix).collect(),
            ] {
                match matches.as_slice() {
                    [] => {}
                    [only] => return Ok(only),
                    several => {
                        return Err(Failure::ambiguous_probe(
                            wanted,
                            &candidates(several.iter().copied()),
                        ));
                    }
                }
            }
        }
        return Err(Failure::unknown_probe(wanted, &candidates(probes)));
    }
    match probes {
        [] => Err(Failure::no_probe()),
        [only] => Ok(only),
        several => Err(Failure::probe_needed(&candidates(several))),
    }
}

/// Probe kind as opi-hub sent it, unknown kinds kept
fn kind(probe: &ProbeIdentity) -> Option<String> {
    serde_json::to_value(&probe.kind)
        .ok()?
        .as_str()
        .map(str::to_owned)
}

fn candidates<'a>(probes: impl IntoIterator<Item = &'a ProbeIdentity>) -> Vec<String> {
    probes
        .into_iter()
        .map(|probe| match &probe.serial {
            Some(serial) => format!("{} (serial {serial})", probe.selector),
            None => probe.selector.clone(),
        })
        .collect()
}

/// List sessions
pub async fn list(client: &Client) -> Result<Rendered, Failure> {
    let sessions = list_sessions(client)
        .await
        .map_err(|error| Failure::client(&error))?;
    Ok(Rendered {
        json: json!({"sessions": Failure::encode(&sessions)?}),
        human: table(&sessions),
    })
}

/// Whether the chip's identity may be what failed
///
/// Not so for a refused clock or wire protocol, a cancelled call or a
/// fault of the setup, the request or a held probe
fn identity_may_have_failed(data: &RpcErrorData) -> bool {
    let other_code = [
        WorkerErrorCode::UnsupportedSpeed.as_str(),
        WorkerErrorCode::TransportSelectFailed.as_str(),
        DetectionWord::Cancelled.as_str(),
    ];
    let other_action = matches!(
        data.action,
        Some(Lenient::Known(
            ErrorAction::FixSetup | ErrorAction::FixRequest | ErrorAction::RetryLater
        ))
    );
    !other_action
        && data
            .code
            .as_deref()
            .is_some_and(|code| !other_code.contains(&code))
}

/// Hint on an unnamed refusal where the chip's identity may have failed
pub(crate) fn attach_hint(target: Option<&str>, error: &ClientError) -> Option<&'static str> {
    let identify_failed = matches!(
        error,
        ClientError::Hub { code: ErrorCode::DetectionFailed, data: Some(data), .. }
            if identity_may_have_failed(data)
    );
    (target.is_none() && identify_failed).then_some(
        "; if the chip's identity could not be read, find its name with `opi target search \
         <part>` and name it (opi session attach --target NAME) to attach without it",
    )
}

/// The wire protocol this session runs on, not what the probe can do
fn transport_in_use(swd: bool, jtag: bool) -> String {
    match (swd, jtag) {
        (true, false) => "SWD".to_owned(),
        (false, true) => "JTAG".to_owned(),
        (true, true) => "SWD and JTAG".to_owned(),
        (false, false) => "neither SWD nor JTAG".to_owned(),
    }
}

async fn list_sessions(client: &Client) -> Result<Vec<SessionStatus>, opi_client::ClientError> {
    Ok(client.call::<SessionList>(()).await?.sessions)
}

/// Sessions a pick with no session flag may choose
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pickable {
    /// Every listed session, for session and control reads
    Listed,
    /// Sessions not detached, for target commands
    Live,
}

/// Pick session, named, else only live one, else exit 2
pub async fn pick(client: &Client, flag: Option<SessionId>) -> Result<SessionId, Failure> {
    pick_from(client, flag, Pickable::Live).await
}

/// Pick session, named, else only listed one, else exit 2
pub async fn pick_listed(client: &Client, flag: Option<SessionId>) -> Result<SessionId, Failure> {
    pick_from(client, flag, Pickable::Listed).await
}

async fn pick_from(
    client: &Client,
    flag: Option<SessionId>,
    pickable: Pickable,
) -> Result<SessionId, Failure> {
    if let Some(id) = flag {
        return Ok(id);
    }
    let sessions = list_sessions(client)
        .await
        .map_err(|error| Failure::client(&error))?;
    choose_session(&sessions, pickable)
}

/// Probe selector of one listed session, refused when GDB cannot join it
pub(crate) async fn selector_of(client: &Client, id: SessionId) -> Result<String, Failure> {
    let sessions = list_sessions(client)
        .await
        .map_err(|error| Failure::client(&error))?;
    let Some(status) = sessions.iter().find(|status| status.session_id == id) else {
        let open: Vec<String> = sessions.iter().map(line).collect();
        return Err(Failure::unknown_session(id, &open));
    };
    // An attach on its probe would open or join another session
    if detached(status) {
        return Err(Failure::usage(&format!(
            "session {id} is detached; `opi session attach` opens a new one"
        )));
    }
    status
        .probe
        .as_ref()
        .map(|probe| probe.selector.clone())
        .ok_or_else(|| Failure::usage(&format!("session {id} has no probe; opi gdb needs one")))
}

/// Only pickable session, else session needed naming every session
pub fn choose_session(
    sessions: &[SessionStatus],
    pickable: Pickable,
) -> Result<SessionId, Failure> {
    let usable: Vec<&SessionStatus> = match pickable {
        Pickable::Listed => sessions.iter().collect(),
        Pickable::Live => sessions.iter().filter(|status| !detached(status)).collect(),
    };
    match usable.as_slice() {
        [only] => Ok(only.session_id),
        _ => Err(Failure::session_needed(
            &sessions.iter().map(line).collect::<Vec<_>>(),
            usable.len(),
        )),
    }
}

/// Session is detached, for pick and watch end
fn detached(status: &SessionStatus) -> bool {
    status.run_state == RunState::Detached
}

/// Session status, a read with no control needed
pub async fn status(client: &Client, flag: Option<SessionId>) -> Result<Rendered, Failure> {
    let id = pick_listed(client, flag).await?;
    let status = client
        .session(id)
        .status()
        .await
        .map_err(|error| Failure::client(&error))?;
    let mut human = format!("session {}\n", status.session_id);
    for (name, value) in fields(&status) {
        // String write cannot fail
        let _ = writeln!(human, "  {name}: {value}");
    }
    Ok(Rendered {
        json: Failure::encode(&status)?,
        human,
    })
}

/// Session capabilities, a read with no control needed
pub async fn capabilities(client: &Client, flag: Option<SessionId>) -> Result<Rendered, Failure> {
    let id = pick_listed(client, flag).await?;
    let capabilities = client
        .session(id)
        .capabilities()
        .await
        .map_err(|error| Failure::client(&error))?;
    Ok(Rendered {
        json: Failure::encode(&capabilities)?,
        human: capabilities_text(id, &capabilities),
    })
}

/// One line per capability, hub-side gaps say why
pub fn capabilities_text(id: SessionId, capabilities: &Capabilities) -> String {
    let yes_no = |value: bool| if value { "yes" } else { "no" }.to_owned();
    let unless = |value: bool, why: &str| {
        if value {
            "yes".to_owned()
        } else {
            format!("no ({why})")
        }
    };
    let lines = [
        ("debug", yes_no(capabilities.debug)),
        ("flash", yes_no(capabilities.flash)),
        (
            "hardware breakpoints",
            yes_no(capabilities.hardware_breakpoints),
        ),
        (
            "hardware breakpoint count",
            capabilities
                .hardware_breakpoint_count
                .map_or_else(|| "not reported".to_owned(), |count| count.to_string()),
        ),
        (
            "software breakpoints",
            unless(
                capabilities.software_breakpoints,
                "opi-hub does not support them yet",
            ),
        ),
        ("watchpoints", yes_no(capabilities.watchpoints)),
        (
            "watchpoint count",
            capabilities
                .watchpoint_count
                .map_or_else(|| "not reported".to_owned(), |count| count.to_string()),
        ),
        (
            "trace",
            unless(capabilities.trace, "opi-hub has no trace yet"),
        ),
        (
            "transport in use",
            transport_in_use(capabilities.swd, capabilities.jtag),
        ),
        (
            "attach under reset",
            yes_no(capabilities.attach_under_reset),
        ),
        (
            "largest memory block",
            format!("{} bytes", capabilities.max_memory_block_bytes),
        ),
    ];
    let mut out = format!(
        "session {id}
"
    );
    for (name, value) in lines {
        // String write cannot fail
        let _ = writeln!(out, "  {name}: {value}");
    }
    out
}

/// Detach session, acquires free control and never seizes
pub async fn detach(client: &Client, flag: Option<SessionId>) -> Result<Rendered, Failure> {
    let id = pick_listed(client, flag).await?;
    let session = client.session(id);
    crate::lease::acquire(&session, "it was not detached").await?;
    let result = session
        .detach()
        .await
        .map_err(|error| Failure::changing(&error))?;
    let json = Failure::encode(&result)?;
    let outcome = json["outcome"].as_str().unwrap_or("-").to_owned();
    if result.target_state_uncertain {
        return Err(Failure::target_state_uncertain(id, &outcome, json));
    }
    Ok(Rendered {
        json,
        human: format!("detached session {id}: {outcome}\n"),
    })
}

/// Watch end reason
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// Ctrl-C, Ctrl-Break on Windows or SIGTERM on Unix
    Interrupted,
    /// Watched session closed
    SessionClosed,
    /// Stdout reader left, seen by a failed write or the pipe watch
    StdoutClosed,
    /// opi-hub sent stop notice, connection ended (exit 0)
    HubStopped(HubStopCause),
}

impl Ended {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::SessionClosed => "session_closed",
            Self::StdoutClosed => "stdout_closed",
            Self::HubStopped(_) => "hub_stopped",
        }
    }

    /// Stop note of a hub stop end, none for other ends
    pub(crate) fn stop_note(&self) -> Option<String> {
        match self {
            Self::HubStopped(cause) => Some(format!("opi-hub stopped: {cause}")),
            Self::Interrupted | Self::SessionClosed | Self::StdoutClosed => None,
        }
    }

    /// Adds the stop cause member to a final document at a hub stop
    pub(crate) fn add_cause(&self, document: &mut Value) {
        if let Self::HubStopped(cause) = self {
            document["cause"] = Value::String(cause.to_string());
        }
    }
}

/// Watch sessions with snapshot, events and final document
///
/// Unknown events pass through as opi-hub sent them
pub async fn watch(
    client: &Client,
    only: Option<SessionId>,
    json_lines: bool,
    out: &Out,
    end: &mut EndSignal,
    options: &Options,
) -> Result<Rendered, Failure> {
    let read_timeout = options.liveness.read_timeout;
    let Some(subscribed) = end.before(client.subscribe()).await else {
        return Ok(final_document(&Ended::Interrupted, 0));
    };
    let (snapshot, mut events) = subscribed.map_err(|error| Failure::client(&error))?;
    if let Some(id) = only
        && !lists(&snapshot, id)
    {
        let open: Vec<String> = snapshot
            .sessions
            .iter()
            .map(|entry| line(&entry.status))
            .collect();
        return Err(Failure::unknown_session(id, &open));
    }
    // Snapshot is first batch, reader gone seen by closed branch
    let snapshot_batch = shown(json_lines, &snapshot_line(&snapshot, only)?, || {
        snapshot_text(&snapshot, only)
    });
    match out
        .send_or_interrupt(snapshot_batch, std::pin::pin!(end.recv()))
        .await
    {
        Sent::Shown => {}
        Sent::StdoutClosed => return Ok(final_document(&Ended::StdoutClosed, 0)),
        Sent::Interrupted => return Ok(final_document(&Ended::Interrupted, 0)),
    }
    let mut watched = Watched::new(only, &snapshot);
    let mut count: u64 = 0;
    // Text feed with GDB reads folded, session column if several
    let mut feed = Feed::new(only.is_none());
    let quiet = Duration::from_millis(FOLD_GAP_MS);
    let ended = loop {
        let event = tokio::select! {
            () = end.recv() => break Ended::Interrupted,
            // Reader left, seen by writer thread
            () = out.closed() => break Ended::StdoutClosed,
            // Print open fold after quiet gap
            () = tokio::time::sleep(quiet), if feed.is_open() => {
                match out.send_or_interrupt(lines(&feed.flush()), std::pin::pin!(end.recv())).await {
                    Sent::Shown => continue,
                    Sent::StdoutClosed => break Ended::StdoutClosed,
                    Sent::Interrupted => break Ended::Interrupted,
                }
            }
            event = events.next() => event,
        };
        let Some(event) = event else {
            // Stream ended by overflow, connection closed or opi-hub stop
            let ended = |error| ended_by(error, count, read_timeout);
            let next = resubscribe(client, &mut watched, &mut feed, out, json_lines, end, ended);
            match next.await? {
                ControlFlow::Continue(next) => {
                    events = next;
                    continue;
                }
                ControlFlow::Break(ended) => break ended,
            }
        };
        let (method, params) = event_line(&event);
        if !watched.shows(&params) {
            continue;
        }
        count += 1;
        let batch = event_batch(&mut feed, json_lines, &method, &params);
        match out
            .send_or_interrupt(batch, std::pin::pin!(end.recv()))
            .await
        {
            Sent::Shown => {}
            Sent::StdoutClosed => break Ended::StdoutClosed,
            Sent::Interrupted => break Ended::Interrupted,
        }
        if only.is_some() && closes(&event) {
            break Ended::SessionClosed;
        }
    };
    // Print open fold before end line unless reader left
    if !matches!(ended, Ended::StdoutClosed) {
        let mut batch = lines(&feed.flush());
        if let Some(stop) = ended.stop_note() {
            batch.note(&stop);
        }
        out.send(batch).await;
    }
    Ok(final_document(&ended, count))
}

/// New subscribe after overflow or stream end
///
/// Loss line and snapshot shown, the new events go on
async fn resubscribe(
    client: &Client,
    watched: &mut Watched,
    feed: &mut Feed,
    out: &Out,
    json_lines: bool,
    end: &mut EndSignal,
    ended: impl FnOnce(ClientError) -> Result<Ended, Failure>,
) -> Result<ControlFlow<Ended, Events>, Failure> {
    let subscribed = tokio::select! {
        () = end.recv() => return Ok(ControlFlow::Break(Ended::Interrupted)),
        () = out.closed() => return Ok(ControlFlow::Break(Ended::StdoutClosed)),
        subscribed = client.subscribe() => subscribed,
    };
    let (snapshot, next) = match subscribed {
        Ok(subscribed) => subscribed,
        Err(error) => {
            return match ended(error) {
                Ok(ended) => Ok(ControlFlow::Break(ended)),
                Err(failure) => {
                    // The failure skips the after-loop batch, so flush here
                    let flushed = lines(&feed.flush());
                    if out
                        .send_or_interrupt(flushed, std::pin::pin!(end.recv()))
                        .await
                        == Sent::Interrupted
                    {
                        return Ok(ControlFlow::Break(Ended::Interrupted));
                    }
                    Err(failure)
                }
            };
        }
    };
    let Some(lost) = watched.subscribed_again(&snapshot) else {
        return Ok(ControlFlow::Break(Ended::SessionClosed));
    };
    let only = watched.only();
    // Snapshot in the form of the first
    let document = snapshot_line(&snapshot, only)?;
    let batch = if json_lines {
        let line = json!({"method": "opi-cli.resubscribed", "params": lost.params()});
        let mut batch = Batch::default();
        batch.out(format!("{line}\n{document}\n"));
        batch
    } else {
        let mut batch = lines(&feed.subscribed_again(lost, now_ms()));
        batch.out(snapshot_text(&snapshot, only));
        batch
    };
    Ok(
        match out
            .send_or_interrupt(batch, std::pin::pin!(end.recv()))
            .await
        {
            Sent::Shown => ControlFlow::Continue(next),
            Sent::StdoutClosed => ControlFlow::Break(Ended::StdoutClosed),
            Sent::Interrupted => ControlFlow::Break(Ended::Interrupted),
        },
    )
}

/// Watch end for a failed new subscribe
fn ended_by(error: ClientError, count: u64, read_timeout: Duration) -> Result<Ended, Failure> {
    match error {
        ClientError::HubStopped(cause) => Ok(Ended::HubStopped(cause)),
        ClientError::Hub { .. }
        | ClientError::Transport(_)
        | ClientError::Closed
        | ClientError::Timeout
        | ClientError::Incompatible { .. } => {
            Err(Failure::watch_closed(count, &error, read_timeout))
        }
        ClientError::Access(_) => Err(Failure::client(&error)),
    }
}

/// One event as a JSON line or feed text, stop line uses local clock
///
/// Routed by method name, an unreadable stop notice still stops
fn event_batch(feed: &mut Feed, json_lines: bool, method: &str, params: &Value) -> Batch {
    if json_lines {
        return shown(
            true,
            &json!({"method": method, "params": params}),
            String::new,
        );
    }
    if opi_protocol::Notification::from_name(method)
        == Some(opi_protocol::Notification::HubStopping)
    {
        return lines(&feed.stopping(params, now_ms()));
    }
    lines(&feed.push(method, params))
}

/// Local clock in ms since the epoch, 0 if before it
fn now_ms() -> u64 {
    crate::diagnostics::unix_ms(SystemTime::now())
}

/// Watch final document with end reason, event count and stop cause
pub(crate) fn final_document(ended: &Ended, count: u64) -> Rendered {
    let mut json = json!({"ended": ended.name(), "events": count});
    ended.add_cause(&mut json);
    Rendered {
        json,
        human: format!("watch ended: {} ({count} event(s))\n", ended.name()),
    }
}

/// Event closes its session, state detached
fn closes(event: &Event) -> bool {
    matches!(event, Event::StateChanged(changed) if detached(&changed.status))
}

/// Feed lines as one stdout batch
fn lines(lines: &[String]) -> Batch {
    let mut batch = Batch::default();
    for line in lines {
        batch.out(format!("{line}\n"));
    }
    batch
}

/// Document as JSON Line or text as one stdout batch
pub(crate) fn shown(json_lines: bool, document: &Value, text: impl FnOnce() -> String) -> Batch {
    let mut batch = Batch::default();
    if json_lines {
        batch.out(format!("{document}\n"));
    } else {
        batch.out(text());
    }
    batch
}

fn snapshot_line(snapshot: &SessionSnapshot, only: Option<SessionId>) -> Result<Value, Failure> {
    let mut encoded = Failure::encode(snapshot)?;
    if let Some(id) = only
        && let Some(sessions) = encoded["sessions"].as_array_mut()
    {
        let id = id.to_string();
        sessions.retain(|entry| entry["status"]["session_id"] == id.as_str());
    }
    Ok(json!({"snapshot": encoded}))
}

fn snapshot_text(snapshot: &SessionSnapshot, only: Option<SessionId>) -> String {
    let sessions: Vec<&SessionStatus> = snapshot
        .sessions
        .iter()
        .map(|entry| &entry.status)
        .filter(|status| only.is_none_or(|id| status.session_id == id))
        .collect();
    let mut text = format!(
        "watching {} session(s) from event {}; Ctrl-C ends\n",
        sessions.len(),
        snapshot.event_seq
    );
    for status in sessions {
        // String write cannot fail
        let _ = writeln!(text, "  {}", line(status));
    }
    text
}

/// Event method and params, unknown events keep opi-hub params
pub fn event_line(event: &Event) -> (String, Value) {
    use opi_protocol::Notification;
    let (notification, params) = match event {
        Event::StateChanged(params) => (Notification::SessionStateChanged, encoded(params)),
        Event::ControlChanged(params) => (Notification::SessionControlChanged, encoded(params)),
        Event::Operation(params) => (Notification::SessionOperation, encoded(params)),
        Event::TargetRecovered(params) => (Notification::SessionTargetRecovered, encoded(params)),
        Event::FlashProgress(params) => (Notification::FlashProgress, encoded(params)),
        Event::Overflowed(params) => (Notification::SessionSubscriptionOverflowed, encoded(params)),
        Event::HubStopping(params) => (Notification::HubStopping, encoded(params)),
        Event::ClientOverflowed {
            first_lost_event_seq,
        } => {
            return (
                "opi-cli.events_dropped".to_owned(),
                json!({FIRST_LOST_EVENT_SEQ: first_lost_event_seq}),
            );
        }
        Event::Unknown { method, params } | Event::Unreadable { method, params, .. } => {
            return (method.clone(), params.clone().unwrap_or(Value::Null));
        }
    };
    (notification.name().to_owned(), params)
}

/// Contract type as JSON, null if encode fails
fn encoded(params: &impl serde::Serialize) -> Value {
    serde_json::to_value(params).unwrap_or(Value::Null)
}

pub fn event_text(method: &str, params: &Value) -> String {
    use opi_protocol::Notification;
    let session = params["session_id"].as_str().unwrap_or("-");
    let detail = match Notification::from_name(method) {
        Some(Notification::SessionStateChanged) => {
            format!("run state {}", text(&params["status"]["run_state"]))
        }
        Some(Notification::SessionControlChanged) => format!(
            "control {} -> {}",
            owner_text(&params["from"]),
            owner_text(&params["to"])
        ),
        Some(Notification::SessionOperation) => format!(
            "{} {}",
            text(&params["operation"]["kind"]),
            text(&params["phase"])
        ),
        Some(Notification::HubStopping) => stopping_text(params),
        Some(Notification::FlashProgress) => progress_text(params),
        Some(Notification::SessionTargetRecovered) => recovered_text(params),
        Some(Notification::SessionSubscriptionOverflowed) | None => params.to_string(),
    };
    format!("{method} {session}: {detail}\n")
}

fn owner_text(owner: &Value) -> String {
    if owner.is_null() {
        return "none".to_owned();
    }
    owner["client_id"]
        .as_str()
        .map_or_else(|| "an unnamed client".to_owned(), str::to_owned)
}

pub fn owner_name(owner: &ControlOwner) -> String {
    client_name(owner.connection_id, owner.client_id.as_deref())
}

/// Client name, else unnamed connection N
pub fn client_name(connection_id: u64, client_id: Option<&str>) -> String {
    client_id.map_or_else(
        || format!("unnamed connection {connection_id}"),
        str::to_owned,
    )
}

/// Session phrase of target, probe, run state and controller
pub fn describe(status: &SessionStatus) -> String {
    let fields = fields(status);
    format!(
        "{} on {}, {}, controller {}",
        fields[2].1, fields[3].1, fields[0].1, fields[1].1
    )
}

/// Session line for refusal lists
fn line(status: &SessionStatus) -> String {
    format!("session {}: {}", status.session_id, describe(status))
}

/// Human columns run state, controller, target and probe
fn fields(status: &SessionStatus) -> [(&'static str, String); 4] {
    let run_state = encoded_text(&status.run_state);
    [
        ("run state", run_state),
        (
            "controller",
            status
                .controller
                .as_ref()
                .map_or_else(|| "none".to_owned(), owner_name),
        ),
        (
            "target",
            status
                .target
                .as_ref()
                .map_or_else(|| "-".to_owned(), |target| target.probe_rs_target.clone()),
        ),
        (
            "probe",
            status
                .probe
                .as_ref()
                .map_or_else(|| "-".to_owned(), |probe| probe.selector.clone()),
        ),
    ]
}

const HEADER: [&str; 5] = ["SESSION", "STATE", "TARGET", "PROBE", "CONTROLLER"];

pub(crate) fn table(sessions: &[SessionStatus]) -> String {
    if sessions.is_empty() {
        return "no open sessions\n".to_owned();
    }
    let rows: Vec<[String; 5]> = sessions
        .iter()
        .map(|status| {
            let [state, controller, target, probe] = fields(status).map(|(_, value)| value);
            [
                status.session_id.to_string(),
                state,
                target,
                probe,
                controller,
            ]
        })
        .collect();
    text_table(HEADER, rows)
}

#[cfg(test)]
mod tests;
