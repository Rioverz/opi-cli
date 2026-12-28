//! Writer thread of stdout and stderr, stalled reader stalls it only

use std::cell::RefCell;
use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use tokio::sync::{mpsc, oneshot, watch};

use crate::exit_codes::Exit;
use crate::lease::NOTE_PREFIX;
use crate::output::{self, Failure, OwnName, Rendered};

/// Few batches held so stall stops command soon, stall tests read it
pub const QUEUE_BATCHES: usize = 64;

/// Output stream of one write
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

/// Ordered writes shown together
#[derive(Debug, Default)]
pub(crate) struct Batch {
    parts: Vec<(Stream, Vec<u8>)>,
}

impl Batch {
    /// Bytes for stdout
    pub(crate) fn out(&mut self, bytes: impl Into<Vec<u8>>) {
        self.push(Stream::Stdout, bytes.into());
    }

    /// Bytes for stderr
    pub(crate) fn err(&mut self, bytes: impl Into<Vec<u8>>) {
        self.push(Stream::Stderr, bytes.into());
    }

    /// Note line on stderr, same prefix as lease notes
    pub(crate) fn note(&mut self, line: &str) {
        self.err(format!("{NOTE_PREFIX}{line}\n"));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    // Join with last write to same stream, skip empty
    fn push(&mut self, stream: Stream, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        match self.parts.last_mut() {
            Some((last, held)) if *last == stream => held.extend_from_slice(&bytes),
            _ => self.parts.push((stream, bytes)),
        }
    }
}

/// Queue item, batch or barrier answered once earlier batches written
#[derive(Debug)]
enum Item {
    Batch(Batch),
    Barrier(oneshot::Sender<()>),
}

/// How a send raced against an end signal ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sent {
    Shown,
    StdoutClosed,
    Interrupted,
}

/// Writer thread of whole run
#[derive(Debug)]
pub struct Writer {
    sender: mpsc::Sender<Item>,
    closed: watch::Receiver<bool>,
    unwritten: Arc<OnceLock<io::Error>>,
    /// Closed flag the pipe watch sets
    #[cfg(target_os = "linux")]
    closing: Arc<watch::Sender<bool>>,
    thread: JoinHandle<()>,
}

impl Writer {
    /// Start thread owning both streams
    pub fn start(stdout: Box<dyn Write + Send>, stderr: Box<dyn Write + Send>) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel(QUEUE_BATCHES);
        let (closed_sender, closed) = watch::channel(false);
        let closing = Arc::new(closed_sender);
        let thread_closing = Arc::clone(&closing);
        let unwritten = Arc::new(OnceLock::new());
        let thread_unwritten = Arc::clone(&unwritten);
        let thread = std::thread::Builder::new()
            .name("opi-out".to_owned())
            .spawn(move || {
                write_all(receiver, &thread_closing, &thread_unwritten, stdout, stderr);
            })?;
        Ok(Self {
            sender,
            closed,
            unwritten,
            #[cfg(target_os = "linux")]
            closing,
            thread,
        })
    }

    /// Also watch a pipe stdout for its reader leaving, else nothing
    #[cfg(target_os = "linux")]
    pub fn watch_reader(&self, stdout: std::os::fd::OwnedFd) -> io::Result<()> {
        use std::os::unix::fs::FileTypeExt;
        let file = std::fs::File::from(stdout);
        if !file.metadata()?.file_type().is_fifo() {
            return Ok(());
        }
        let stdout = std::os::fd::OwnedFd::from(file);
        let closing = Arc::clone(&self.closing);
        // Never joined, as stdin, so it never holds the end
        std::thread::Builder::new()
            .name("opi-reader".to_owned())
            .spawn(move || watch_pipe(&stdout, &closing))?;
        Ok(())
    }

    /// Handle for commands to send through
    pub fn handle(&self) -> Out {
        Out {
            sender: self.sender.clone(),
            closed: self.closed.clone(),
            unwritten: Arc::clone(&self.unwritten),
        }
    }

    /// Write queued batches then join, every handle dropped first
    pub fn finish(self) {
        drop(self.sender);
        // Thread panic already lost its output
        self.thread.join().ok();
    }
}

/// Sending side of the writer
#[derive(Debug, Clone)]
pub struct Out {
    sender: mpsc::Sender<Item>,
    closed: watch::Receiver<bool>,
    unwritten: Arc<OnceLock<io::Error>>,
}

impl Out {
    /// Queue batch once space frees, false when stdout closed
    ///
    /// Cancel safe, dropped send queues nothing
    pub(crate) async fn send(&self, batch: Batch) -> bool {
        if !batch.is_empty() && self.sender.send(Item::Batch(batch)).await.is_err() {
            return false;
        }
        !*self.closed.borrow()
    }

    /// Batches queued and not yet written
    pub(crate) fn waiting(&self) -> usize {
        self.sender.max_capacity() - self.sender.capacity()
    }

    /// Send unless an end signal comes first
    pub(crate) async fn send_or_interrupt(
        &self,
        batch: Batch,
        interrupted: Pin<&mut impl Future<Output = ()>>,
    ) -> Sent {
        tokio::select! {
            biased;
            () = interrupted => Sent::Interrupted,
            shown = self.send(batch) => if shown { Sent::Shown } else { Sent::StdoutClosed },
        }
    }

    /// Wait until earlier batches are written
    pub(crate) async fn drained(&self) {
        let (done, written) = oneshot::channel();
        if self.sender.send(Item::Barrier(done)).await.is_ok() {
            written.await.ok();
        }
    }

    /// Failure of a stdout write, None when only its reader left
    pub(crate) fn unwritable(&self) -> Option<Failure> {
        self.unwritten.get().map(unwritable)
    }

    /// Exit of a streaming command once its output is written
    ///
    /// Lost stdout is told once and turns only exit 0 into its own
    ///   told: the command already failed with it
    pub(crate) async fn settle(&self, exit: Exit, told: bool) -> Exit {
        self.drained().await;
        let Some(failure) = self.unwritable().filter(|_| !told) else {
            return exit;
        };
        let (line, lost) = final_document(false, Err(failure));
        self.send(line).await;
        if exit == Exit::Ok { lost } else { exit }
    }

    /// Resolve once stdout closed by write or pipe watch
    pub(crate) async fn closed(&self) {
        let mut closed = self.closed.clone();
        if closed.wait_for(|closed| *closed).await.is_err() {
            // Thread gone without a failed write
            std::future::pending::<()>().await;
        }
    }
}

/// Stdout cannot be written, same class as a report file
fn unwritable(error: &io::Error) -> Failure {
    Failure::own(
        Exit::Usage,
        OwnName::UnwritableFile,
        format!("cannot write stdout: {error}"),
    )
}

/// Final document as one batch, with its exit
pub(crate) fn final_document(json: bool, outcome: Result<Rendered, Failure>) -> (Batch, Exit) {
    let batch = RefCell::new(Batch::default());
    let exit = output::print(
        json,
        outcome,
        &mut Recorder {
            stream: Stream::Stdout,
            batch: &batch,
        },
        &mut Recorder {
            stream: Stream::Stderr,
            batch: &batch,
        },
    );
    (batch.into_inner(), exit)
}

/// Writer recording into shared batch in order
struct Recorder<'a> {
    stream: Stream,
    batch: &'a RefCell<Batch>,
}

impl Write for Recorder<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.batch.borrow_mut().push(self.stream, bytes.to_vec());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Write batches, skip stdout once it failed, ignore stderr errors
///
///   unwritten: set by a stdout error other than its reader leaving
fn write_all(
    mut receiver: mpsc::Receiver<Item>,
    closed: &watch::Sender<bool>,
    unwritten: &OnceLock<io::Error>,
    mut stdout: Box<dyn Write + Send>,
    mut stderr: Box<dyn Write + Send>,
) {
    let mut stdout_open = true;
    while let Some(item) = receiver.blocking_recv() {
        let batch = match item {
            Item::Batch(batch) => batch,
            Item::Barrier(done) => {
                done.send(()).ok();
                continue;
            }
        };
        // Flush each part so both streams keep their order
        for (stream, bytes) in &batch.parts {
            match stream {
                Stream::Stdout if stdout_open => {
                    if let Err(error) = stdout.write_all(bytes).and_then(|()| stdout.flush()) {
                        stdout_open = false;
                        if error.kind() != io::ErrorKind::BrokenPipe {
                            unwritten.set(error).ok();
                        }
                    }
                }
                Stream::Stdout => {}
                Stream::Stderr => {
                    stderr.write_all(bytes).and_then(|()| stderr.flush()).ok();
                }
            }
        }
        if !stdout_open {
            closed.send_replace(true);
        }
    }
}

/// Wait on pipe write end until reader left, then close the writer
#[cfg(target_os = "linux")]
fn watch_pipe(stdout: &std::os::fd::OwnedFd, closed: &watch::Sender<bool>) {
    use nix::errno::Errno;
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    let mut fds = [PollFd::new(stdout.as_fd(), PollFlags::empty())];
    loop {
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) => break,
            Err(Errno::EINTR) => {}
            // Write-time detection still works
            Err(_) => return,
        }
    }
    // Any other wake returns too, so the untimed wait never spins
    let gone = PollFlags::POLLERR | PollFlags::POLLHUP;
    if fds[0]
        .revents()
        .is_some_and(|revents| revents.intersects(gone))
    {
        closed.send_replace(true);
    }
}

#[cfg(test)]
mod tests;
