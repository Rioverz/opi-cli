//! Stalled reader of a spawned opi-cli stdout

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use opi_hub::{HubServerTask, RpcState, SupervisorConfig};
use opi_protocol::Liveness;

use super::hub::{catalog, hub_server};
use super::{command, command_with_stdin, interrupt, own_process_group, temp_dir};

/// opi-hub read timeout of the stall tests, shorter than default
pub const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// opi-hub liveness of the stall tests, four pings per read timeout
pub const LIVENESS: Liveness = Liveness {
    ping_interval: Duration::from_millis(250),
    read_timeout: READ_TIMEOUT,
    close_bound: Liveness::DEFAULT.close_bound,
};
/// Stall the hub must outlast, three read timeouts
pub const STALL: Duration = READ_TIMEOUT.saturating_mul(3);
/// Child stdout pipe size, upper bound, the pipe(7) default capacity
#[cfg(not(windows))]
pub const PIPE_BYTES: usize = 65_536;
/// Child stdout pipe size, upper bound
///
/// Measured with rustc 1.95.0, writes of 1 to 65536 bytes stop there
#[cfg(windows)]
pub const PIPE_BYTES: usize = 65_536;
/// Wait for output or an end, a test bound not product timing
pub const BOUND: Duration = Duration::from_secs(30);

/// In-process hub with shortened liveness, status polled if asked
pub async fn stall_hub(config: SupervisorConfig, poll: Option<Duration>) -> HubServerTask {
    let mut server = hub_server(RpcState::with_supervisor(config, catalog())).liveness(LIVENESS);
    if let Some(interval) = poll {
        server = server.poll_status(interval);
    }
    server.spawn().await.unwrap()
}

/// Wall clock in Unix ms, same base as opi-hub event times
pub fn unix_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    u64::try_from(since.as_millis()).unwrap()
}

/// How a stalled run ended
#[derive(Debug)]
pub struct Ended {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Ended {
    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Spawned opi-cli with a stdout reader the test can stop
pub struct Stalled {
    child: Child,
    reading: Arc<AtomicBool>,
    chunks: mpsc::Receiver<Vec<u8>>,
    out: Vec<u8>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_done: mpsc::Receiver<()>,
    stdin: Option<ChildStdin>,
    _data: tempfile::TempDir,
}

impl Stalled {
    /// Start opi-cli with args, reading stdout or stalled from the start
    pub fn start(args: &[&str], stdin: bool, reading: bool) -> Self {
        Self::start_in(args, temp_dir(), stdin, reading)
    }

    /// Start opi-cli as `start` does, with this hub data root
    pub fn start_in(args: &[&str], data: tempfile::TempDir, stdin: bool, reading: bool) -> Self {
        let vars = [("OPI_HUB_DATA_DIR".to_owned(), OsString::from(data.path()))];
        let program = Path::new(env!("CARGO_BIN_EXE_opi"));
        let mut command = if stdin {
            command_with_stdin(program, args, &vars)
        } else {
            command(program, args, &vars)
        };
        own_process_group(&mut command);
        let mut child = command.spawn().expect("opi runs");
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let reading = Arc::new(AtomicBool::new(reading));
        let (sender, chunks) = mpsc::channel();
        let gate = Arc::clone(&reading);
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            loop {
                // No read call while stalled, so the pipe fills
                while !gate.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                match stdout.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if sender.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let (done, stderr_done) = mpsc::channel();
        let mut pipe = child.stderr.take().unwrap();
        let held = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(read) = pipe.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                held.lock().unwrap().extend_from_slice(&buffer[..read]);
            }
            let _ = done.send(());
        });
        Self {
            child,
            reading,
            chunks,
            out: Vec::new(),
            stderr,
            stderr_done,
            stdin,
            _data: data,
        }
    }

    /// Stop reading stdout, a read already waiting may still finish
    pub fn stall(&mut self) {
        self.reading.store(false, Ordering::SeqCst);
        self.take();
    }

    /// Wait until the unread stdout is full, then for the queue behind it
    pub async fn filled(&self) {
        // The child's own stdout, opened once more as a write end
        #[cfg(target_os = "linux")]
        {
            let stdout = format!("/proc/{}/fd/1", self.child.id());
            let writer = std::fs::OpenOptions::new().write(true).open(stdout);
            super::filled(std::os::fd::OwnedFd::from(writer.unwrap()).into()).await;
        }
        #[cfg(not(target_os = "linux"))]
        tokio::time::sleep(super::FILL_WAIT).await;
    }

    /// Read stdout again, wall clock of the resume in Unix ms
    pub fn resume(&mut self) -> u64 {
        let now = unix_ms();
        self.reading.store(true, Ordering::SeqCst);
        now
    }

    /// Stdout read so far
    pub fn out(&mut self) -> &[u8] {
        self.take();
        &self.out
    }

    pub fn text(&mut self) -> String {
        String::from_utf8_lossy(self.out()).into_owned()
    }

    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().unwrap()).into_owned()
    }

    /// Stdout once wanted holds for it, bounded
    pub fn until(&mut self, what: &str, wanted: impl Fn(&[u8]) -> bool) -> String {
        let started = Instant::now();
        while !wanted(&self.out) {
            let left = BOUND.saturating_sub(started.elapsed());
            match self.chunks.recv_timeout(left) {
                Ok(chunk) => self.out.extend(chunk),
                Err(error) => panic!(
                    "opi never printed {what} ({error}); stdout {:?}; stderr {:?}",
                    String::from_utf8_lossy(&self.out),
                    self.stderr()
                ),
            }
        }
        String::from_utf8_lossy(&self.out).into_owned()
    }

    /// Read until a whole stdout line matches, each line checked once
    pub fn until_line(&mut self, what: &str, wanted: impl Fn(&str) -> bool) {
        let started = Instant::now();
        let mut scanned = 0;
        loop {
            while let Some(at) = self.out[scanned..].iter().position(|byte| *byte == b'\n') {
                let line = String::from_utf8_lossy(&self.out[scanned..scanned + at]).into_owned();
                scanned += at + 1;
                if wanted(&line) {
                    return;
                }
            }
            let left = BOUND.saturating_sub(started.elapsed());
            match self.chunks.recv_timeout(left) {
                Ok(chunk) => self.out.extend(chunk),
                Err(error) => panic!(
                    "opi never printed {what} ({error}); stderr {:?}",
                    self.stderr()
                ),
            }
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    pub fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    pub fn interrupt(&self) {
        interrupt(&self.child);
    }

    /// Exit within bound then all output, fails if still running
    pub fn ended(&mut self, bound: Duration) -> Ended {
        self.reading.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let code = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status.code();
            }
            assert!(
                started.elapsed() < bound,
                "opi still ran {bound:?} later; stderr {:?}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        while let Ok(chunk) = self.chunks.recv_timeout(BOUND) {
            self.out.extend(chunk);
        }
        let _ = self.stderr_done.recv_timeout(BOUND);
        Ended {
            code,
            stdout: std::mem::take(&mut self.out),
            stderr: self.stderr(),
        }
    }

    fn take(&mut self) {
        while let Ok(chunk) = self.chunks.try_recv() {
            self.out.extend(chunk);
        }
    }
}

impl Drop for Stalled {
    fn drop(&mut self) {
        // Kill only own child
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
