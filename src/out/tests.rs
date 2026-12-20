use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use serde_json::json;

use super::{Batch, QUEUE_BATCHES, Stream, Writer, final_document};
use crate::exit_codes::Exit;
use crate::output::{Failure, Rendered};

/// Wait for a step that must happen, a test bound not product timing
const BOUND: Duration = Duration::from_secs(5);
/// Wait showing a step has not happened
const STILL: Duration = Duration::from_millis(200);

type Record = Arc<Mutex<Vec<(Stream, Vec<u8>)>>>;

/// Writer recording every write with its stream
struct Recording {
    stream: Stream,
    record: Record,
}

impl Write for Recording {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.record
            .lock()
            .unwrap()
            .push((self.stream, bytes.to_vec()));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writer whose every write fails as a reader gone
struct Gone;

impl Write for Gone {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Gate state: held, then passed or failed
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Held,
    Pass,
    Fail,
}

/// Stdout whose writes wait until the test opens the gate
struct Gated {
    gate: Arc<(Mutex<Gate>, Condvar)>,
    inner: Recording,
}

impl Write for Gated {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let (state, changed) = &*self.gate;
        let state = changed
            .wait_while(state.lock().unwrap(), |gate| *gate == Gate::Held)
            .unwrap();
        if *state == Gate::Fail {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        drop(state);
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn open(gate: &Arc<(Mutex<Gate>, Condvar)>, to: Gate) {
    *gate.0.lock().unwrap() = to;
    gate.1.notify_all();
}

fn recording(stream: Stream, record: &Record) -> Box<dyn Write + Send> {
    Box::new(Recording {
        stream,
        record: Arc::clone(record),
    })
}

/// Writer over recording stdout and stderr
fn recorded() -> (Writer, Record) {
    let record = Record::default();
    let writer = Writer::start(
        recording(Stream::Stdout, &record),
        recording(Stream::Stderr, &record),
    )
    .unwrap();
    (writer, record)
}

/// Writer with a gated stdout, gate held
fn gated() -> (Writer, Record, Arc<(Mutex<Gate>, Condvar)>) {
    let record = Record::default();
    let gate = Arc::new((Mutex::new(Gate::Held), Condvar::new()));
    let stdout = Gated {
        gate: Arc::clone(&gate),
        inner: Recording {
            stream: Stream::Stdout,
            record: Arc::clone(&record),
        },
    };
    let writer = Writer::start(Box::new(stdout), recording(Stream::Stderr, &record)).unwrap();
    (writer, record, gate)
}

fn batch(parts: &[(Stream, &str)]) -> Batch {
    let mut batch = Batch::default();
    for (stream, text) in parts {
        match stream {
            Stream::Stdout => batch.out(*text),
            Stream::Stderr => batch.err(*text),
        }
    }
    batch
}

fn written(record: &Record) -> Vec<(Stream, String)> {
    record
        .lock()
        .unwrap()
        .iter()
        .map(|(stream, bytes)| (*stream, String::from_utf8_lossy(bytes).into_owned()))
        .collect()
}

/// Finish on a thread, fails if it hangs
fn finished(writer: Writer) {
    let (done, finish) = mpsc::channel();
    std::thread::spawn(move || {
        writer.finish();
        let _ = done.send(());
    });
    finish.recv_timeout(BOUND).expect("finish returned");
}

#[tokio::test]
async fn mixed_stdout_and_stderr_batches_are_written_in_order() {
    let (writer, record) = recorded();
    let out = writer.handle();
    let first = batch(&[
        (Stream::Stdout, "a"),
        (Stream::Stderr, "b"),
        (Stream::Stdout, "c"),
    ]);
    assert!(out.send(first).await);
    assert!(
        out.send(batch(&[(Stream::Stderr, "d"), (Stream::Stdout, "e")]))
            .await
    );
    drop(out);
    finished(writer);
    let expected: Vec<(Stream, String)> = [
        (Stream::Stdout, "a"),
        (Stream::Stderr, "b"),
        (Stream::Stdout, "c"),
        (Stream::Stderr, "d"),
        (Stream::Stdout, "e"),
    ]
    .iter()
    .map(|(stream, text)| (*stream, (*text).to_owned()))
    .collect();
    assert_eq!(written(&record), expected);
}

#[tokio::test]
async fn a_failing_stdout_sets_stdout_closed_and_stderr_is_still_written() {
    let record = Record::default();
    let writer = Writer::start(Box::new(Gone), recording(Stream::Stderr, &record)).unwrap();
    let out = writer.handle();
    out.send(batch(&[(Stream::Stdout, "x"), (Stream::Stderr, "y")]))
        .await;
    out.drained().await;
    assert!(
        !out.send(batch(&[(Stream::Stderr, "z")])).await,
        "a send after the stdout error reports it closed"
    );
    drop(out);
    finished(writer);
    assert_eq!(
        written(&record),
        vec![
            (Stream::Stderr, "y".to_owned()),
            (Stream::Stderr, "z".to_owned())
        ]
    );
}

#[tokio::test]
async fn a_waiting_sender_is_freed_by_a_stdout_error() {
    let (writer, _record, gate) = gated();
    let out = writer.handle();
    // One batch held by the blocked thread, the queue full behind it
    for _ in 0..=QUEUE_BATCHES {
        assert!(out.send(batch(&[(Stream::Stdout, "line\n")])).await);
    }
    let waiting = {
        let out = out.clone();
        tokio::spawn(async move { out.send(batch(&[(Stream::Stdout, "more\n")])).await })
    };
    tokio::time::sleep(STILL).await;
    assert!(!waiting.is_finished(), "the queue was not full");
    open(&gate, Gate::Fail);
    let shown = tokio::time::timeout(BOUND, waiting)
        .await
        .expect("the waiting sender was freed")
        .unwrap();
    assert!(!shown, "the freed send reports stdout closed");
    drop(out);
    finished(writer);
}

#[tokio::test]
async fn drained_answers_only_after_earlier_batches_are_written() {
    let (writer, record, gate) = gated();
    let out = writer.handle();
    assert!(out.send(batch(&[(Stream::Stdout, "a")])).await);
    assert!(
        tokio::time::timeout(STILL, out.drained()).await.is_err(),
        "drained answered before the batch was written"
    );
    open(&gate, Gate::Pass);
    tokio::time::timeout(BOUND, out.drained())
        .await
        .expect("drained answered once written");
    assert_eq!(written(&record), vec![(Stream::Stdout, "a".to_owned())]);
    drop(out);
    finished(writer);
}

#[test]
fn final_document_keeps_its_stdout_and_stderr_order() {
    let failure = Failure::usage("bad flag");
    let exit = failure.exit;
    let (batch, got) = final_document(true, Err(failure));
    assert_eq!(got, exit);
    let parts: Vec<(Stream, String)> = batch
        .parts
        .iter()
        .map(|(stream, bytes)| (*stream, String::from_utf8_lossy(bytes).into_owned()))
        .collect();
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert_eq!(parts[0].0, Stream::Stdout);
    assert!(parts[0].1.contains("\"ok\":false"), "{parts:?}");
    assert_eq!(
        parts[1],
        (Stream::Stderr, "opi: error: bad flag\n".to_owned())
    );

    let rendered = Rendered {
        json: json!({"done": true}),
        human: "done\n".to_owned(),
    };
    let (batch, got) = final_document(false, Ok(rendered));
    assert_eq!(got, Exit::Ok);
    assert_eq!(batch.parts, vec![(Stream::Stdout, b"done\n".to_vec())]);
}

#[tokio::test]
async fn closed_resolves_after_a_stdout_error_and_not_before() {
    let (writer, _record, gate) = gated();
    let out = writer.handle();
    assert!(out.send(batch(&[(Stream::Stdout, "a")])).await);
    assert!(
        tokio::time::timeout(STILL, out.closed()).await.is_err(),
        "closed resolved before any stdout error"
    );
    open(&gate, Gate::Fail);
    tokio::time::timeout(BOUND, out.closed())
        .await
        .expect("closed resolved after the stdout error");
    drop(out);
    finished(writer);
}

#[tokio::test]
async fn closed_stays_pending_when_every_write_succeeded() {
    let (writer, _record) = recorded();
    let out = writer.handle();
    assert!(out.send(batch(&[(Stream::Stdout, "a")])).await);
    out.drained().await;
    assert!(
        tokio::time::timeout(STILL, out.closed()).await.is_err(),
        "closed resolved with no stdout error"
    );
    drop(out);
    finished(writer);
}

#[test]
fn finish_returns_once_a_live_handle_was_dropped() {
    let (writer, _record) = recorded();
    let handle = writer.handle();
    drop(handle);
    finished(writer);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_pipe_whose_reader_left_closes_the_writer_without_a_write() {
    let (reader, stdout) = std::io::pipe().unwrap();
    let record = Record::default();
    let writer = Writer::start(
        Box::new(stdout.try_clone().unwrap()),
        recording(Stream::Stderr, &record),
    )
    .unwrap();
    writer.watch_reader(stdout.into()).unwrap();
    let out = writer.handle();
    drop(reader);
    tokio::time::timeout(BOUND, out.closed())
        .await
        .expect("closed resolved with no batch sent");
    assert!(record.lock().unwrap().is_empty());
    drop(out);
    finished(writer);
}
