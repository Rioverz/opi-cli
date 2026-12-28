//! Semihosting console text of a session, until the firmware exits

use std::fmt::Write;
use std::num::NonZeroU32;
use std::time::Duration;

use opi_client::{Client, ClientError};
use opi_protocol::{
    ErrorCode, RttFrom, RttWaitMs, SemihostingExit, SemihostingStream, SemihostingText, SessionId,
};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::commands::SemihostingArgs;
use crate::end::EndSignal;
use crate::exit_codes::Exit;
use crate::out::{Batch, Out};
use crate::output::{Failure, OwnName, Rendered};
use crate::rtt::{self, Limits};
use crate::session::{self, Ended};

/// opi-hub refusal for a session attached without the console
const SEMIHOSTING_OFF: &str = "semihosting is off for this session";
/// Hint added when a read gets that refusal
const OFF_HINT: &str = "; semihosting is set when a session starts: opi session detach (this ends \
     the session for every client), then opi session attach --semihosting, then opi debug reset";
/// A read answers once no new text came for this long
///
/// opi-hub brings text on its 100 ms status poll. On a real board
/// pushes came at least 88 ms apart, even from a printf loop with
/// no pause, so this ends a read after each push and adds about
/// 50 ms per push. A repoll after served calls could in theory
/// hold a read to its full wait, but the board never showed it
const IDLE: NonZeroU32 = NonZeroU32::new(50).expect("50 is not zero");
/// Most reads after an exit, so a new run cannot keep them going
const MAX_DRAIN_READS: u32 = 1024;
/// End line of a success exit
const EXIT_SUCCESS: &str = "firmware exited: success";

/// Counts over the run, for the notes and the final document
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    lost: u64,
    /// Session total at the last reply
    unsupported: u64,
    stdout: u64,
    stderr: u64,
    /// Cursor after the last reply shown
    next: Option<u64>,
}

/// How the reading stopped
enum Finished {
    /// The exit and the reply that brought it, not shown yet
    Exited {
        exit: SemihostingExit,
        last: SemihostingText,
    },
    Ended(Ended),
}

/// True for opi-hub refusal of a session without the console
fn is_off(error: &ClientError) -> bool {
    matches!(error, ClientError::Hub { code: ErrorCode::InvalidParams, message, .. }
        if message == SEMIHOSTING_OFF)
}

/// Run `opi semihosting`, exit 0 only on a firmware success exit
///
///   json: all firmware text goes to stderr (stdout: the document)
pub(crate) async fn run(
    client: &Client,
    args: &SemihostingArgs,
    read_cap: Duration,
    json: bool,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let Some(picked) = end
        .before(session::pick(client, args.session.session))
        .await
    else {
        return Err(interrupted(out).await);
    };
    let id = picked?;
    let limits = Limits::new()?;
    let mut reading = Reading {
        client,
        id,
        out,
        from: args.from,
        read_cap,
        json,
        tally: Tally::default(),
        waited: Duration::ZERO,
    };
    let finished = tokio::select! {
        biased;
        () = end.recv() => Ok(Finished::Ended(Ended::Interrupted)),
        // Reader left, seen by writer thread
        () = out.closed() => Ok(Finished::Ended(Ended::StdoutClosed)),
        finished = reading.read_loop(limits) => finished,
    };
    // Outside the select, so a signal or closed stdout keeps the verdict
    if let Ok(Finished::Exited { last, .. }) = &finished
        && reading.show(last).await
        && !last.text.is_empty()
    {
        reading.drain(limits).await;
    }
    if let (Ok(Finished::Ended(Ended::StdoutClosed)), Some(failure)) = (&finished, out.unwritable())
    {
        return Err(failure);
    }
    let tally = reading.tally;
    let mut batch = Batch::default();
    let outcome = match finished? {
        Finished::Exited { exit, .. } => {
            batch.err(format!("{}\n", exit_line(&exit)));
            let document = document(Some(id), &tally, Some(&exit), None);
            if exit.success {
                Ok(rendered(document))
            } else {
                Err(Failure::firmware_failed(document))
            }
        }
        Finished::Ended(ended) => {
            ended_lines(&mut batch, &ended);
            let document = document(Some(id), &tally, None, Some(&ended));
            Err(ended_failure(&ended, document))
        }
    };
    out.send(batch).await;
    outcome
}

/// Interrupted end before a session was picked (exit 10)
pub(crate) async fn interrupted(out: &Out) -> Failure {
    let mut batch = Batch::default();
    ended_lines(&mut batch, &Ended::Interrupted);
    out.send(batch).await;
    let document = document(None, &Tally::default(), None, Some(&Ended::Interrupted));
    ended_failure(&Ended::Interrupted, document)
}

/// Failure of an end with no firmware verdict, the document as data
fn ended_failure(ended: &Ended, document: Value) -> Failure {
    let (exit, name) = match ended {
        Ended::Interrupted => (Exit::Cancelled, OwnName::Interrupted),
        Ended::HubStopped(_) => (Exit::Hub, OwnName::HubStopped),
        Ended::SessionClosed => (Exit::Uncertain, OwnName::SessionClosed),
        Ended::StdoutClosed => (Exit::Uncertain, OwnName::StdoutClosed),
    };
    let mut message = format!(
        "semihosting ended before the firmware exited: {}",
        ended.name()
    );
    if let Some(stop) = ended.stop_note() {
        // Write to String cannot fail
        let _ = write!(message, " ({stop})");
    }
    let mut failure = Failure::own(exit, name, message);
    failure.data = Some(document);
    failure
}

/// Reader state of one run
struct Reading<'a> {
    client: &'a Client,
    id: SessionId,
    out: &'a Out,
    /// Cursor of the next read
    from: RttFrom,
    /// Read calls waiting this long with no answer end the run
    read_cap: Duration,
    /// Firmware stdout text goes to stderr too
    json: bool,
    tally: Tally,
    /// Time read calls waited since the last answer
    waited: Duration,
}

impl Reading<'_> {
    /// Read and show until the firmware exits or the run ends
    async fn read_loop(&mut self, limits: Limits) -> Result<Finished, Failure> {
        let session = self.client.session(self.id);
        loop {
            let called = Instant::now();
            let read =
                session.semihosting_read(self.from, limits.max_bytes, limits.wait, Some(IDLE));
            let error = match read.await {
                Ok(mut reply) => {
                    self.waited = Duration::ZERO;
                    // Shown after the select, so a closed stdout keeps it
                    if let Some(exit) = reply.exit.take() {
                        return Ok(Finished::Exited { exit, last: reply });
                    }
                    if !self.show(&reply).await {
                        return Ok(Finished::Ended(Ended::StdoutClosed));
                    }
                    continue;
                }
                Err(error) => error,
            };
            // Only time inside read calls counts
            if matches!(error, ClientError::Timeout) {
                self.waited += called.elapsed();
                if self.waited < self.read_cap {
                    let mut note = Batch::default();
                    note.note("a semihosting read got no answer in time; reading again from the same byte");
                    if self.out.send(note).await {
                        continue;
                    }
                    return Ok(Finished::Ended(Ended::StdoutClosed));
                }
            }
            if is_off(&error) {
                let mut failure = Failure::client(&error);
                failure.message.push_str(OFF_HINT);
                return Err(failure);
            }
            return rtt::read_ended(error, "semihosting reading", self.read_cap)
                .map(Finished::Ended);
        }
    }

    /// Read and show with no wait until a reply has no text
    ///
    /// One read holds one stream run, so text after an exit can take
    /// many reads. A failed read or a closed stdout ends it and keeps
    /// the exit, and a reply with no exit is not shown (a new run)
    async fn drain(&mut self, limits: Limits) {
        let session = self.client.session(self.id);
        for _ in 0..MAX_DRAIN_READS {
            let read =
                session.semihosting_read(self.from, limits.max_bytes, RttWaitMs::default(), None);
            let Ok(reply) = read.await else {
                return;
            };
            if reply.text.is_empty() || reply.exit.is_none() || !self.show(&reply).await {
                return;
            }
        }
        let mut note = Batch::default();
        let next = self.tally.next.unwrap_or_default();
        note.note(&format!(
            "text may be left after the exit; read on with --from {next}"
        ));
        self.out.send(note).await;
    }

    /// Show one reply as one batch, false when stdout closed
    ///
    /// Counts and cursor move only once the batch is shown
    async fn show(&mut self, reply: &SemihostingText) -> bool {
        let mut tally = self.tally;
        let mut batch = Batch::default();
        if reply.lost > 0 {
            tally.lost = tally.lost.saturating_add(reply.lost);
            batch.note(&format!(
                "{} bytes lost; opi-hub's semihosting buffer was full",
                reply.lost
            ));
        }
        if reply.unsupported > tally.unsupported {
            tally.unsupported = reply.unsupported;
            batch.note(&format!(
                "the firmware made {} calls OPI does not serve",
                reply.unsupported
            ));
        }
        let bytes = reply.text.len() as u64;
        let stderr = reply.stream.known() == Some(&SemihostingStream::Stderr);
        // Under --json stdout holds only the final document
        let to_stderr = stderr || self.json;
        if stderr {
            tally.stderr = tally.stderr.saturating_add(bytes);
        } else {
            if reply.stream.known().is_none() && bytes > 0 {
                let to = if to_stderr { "stderr" } else { "stdout" };
                batch.note(&format!(
                    "text of a stream this opi-cli does not know follows on {to}"
                ));
            }
            tally.stdout = tally.stdout.saturating_add(bytes);
        }
        if to_stderr {
            batch.err(reply.text.as_bytes());
        } else {
            batch.out(reply.text.as_bytes());
        }
        tally.next = Some(reply.next);
        let shown = self.out.send(batch).await;
        if shown {
            self.tally = tally;
            self.from = RttFrom::Offset(reply.next);
        }
        shown
    }
}

/// Exit 10 at the second signal, only a firmware success gives 0
pub(crate) async fn exit_on_second(mut signal: EndSignal) {
    signal.recv().await;
    signal.recv().await;
    std::process::exit(i32::from(Exit::Cancelled.code()));
}

/// End line of an exit, each failure member only when sent
fn exit_line(exit: &SemihostingExit) -> String {
    if exit.success {
        return EXIT_SUCCESS.to_owned();
    }
    let mut line = String::from("firmware exited: error");
    // Write to String cannot fail
    if let Some(reason) = exit.reason {
        let _ = write!(line, ", reason {reason:#x}");
    }
    if let Some(status) = exit.exit_status {
        let _ = write!(line, ", status {status}");
    }
    if let Some(subcode) = exit.subcode {
        let _ = write!(line, ", subcode {subcode}");
    }
    line
}

/// Stop note and end line of an end without an exit
fn ended_lines(batch: &mut Batch, ended: &Ended) {
    if let Some(stop) = ended.stop_note() {
        batch.note(&stop);
    }
    batch.err(format!("semihosting ended: {}\n", ended.name()));
}

/// Final document, the exit as opi-hub sent it
fn document(
    id: Option<SessionId>,
    tally: &Tally,
    exit: Option<&SemihostingExit>,
    ended: Option<&Ended>,
) -> Value {
    let mut document = json!({
        "session_id": id,
        "lost": tally.lost,
        "unsupported": tally.unsupported,
        "bytes": {"stdout": tally.stdout, "stderr": tally.stderr},
        "next": tally.next,
    });
    if let Some(exit) = exit {
        document["exit"] = json!(exit);
    }
    if let Some(ended) = ended {
        document["ended"] = Value::from(ended.name());
        ended.add_cause(&mut document);
    }
    document
}

/// Result whose text already went out, so no human text
fn rendered(json: Value) -> Rendered {
    Rendered {
        json,
        human: String::new(),
    }
}
