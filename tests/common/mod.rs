//! Integration test helpers, sandboxed opi-cli runs and golden files

// Each test file uses its own part
#![allow(dead_code)]

pub mod golden;
pub mod hub;
pub mod install;
pub mod publish;
pub mod release;
pub mod report;
pub mod stall;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use opi_protocol::{HostOs, HubPaths, SESSIONS_DIR};
use opi_symbols::test_elf::TestElf;
use serde_json::Value;

pub use golden::golden;

/// User name the tests give opi-cli when the environment has none
pub const TEST_USER: &str = "opi-test-user";
/// Longest opi-cli run in a test
pub const RUN_BOUND: Duration = Duration::from_mins(1);
/// Wait for a line of a running watch or RTT run, or a command end
pub const LINE_BOUND: Duration = Duration::from_secs(20);
/// RTT control block symbol and its address on a big-RAM chip
pub const CONTROL_BLOCK: &str = "_SEGGER_RTT";
pub const CONTROL_BLOCK_ADDRESS: u32 = 0x2400_0000;
/// ELF object symbol info and the builder text section
const GLOBAL_OBJECT: u8 = (1 << 4) | 1;
pub const TEXT_SECTION: u16 = 1;
/// opi-hub URL with no listener, so hub contact fails another way
pub const CLOSED_URL: &str = "wss://127.0.0.1:1";
/// Run variables pointing opi-cli at the closed URL
pub const CLOSED: [(&str, &str); 1] = [("OPI_HUB_URL", CLOSED_URL)];
/// Exit wait after a signal, a test margin not product timing
pub const SIGNAL_MARGIN: Duration = Duration::from_secs(5);
/// Wait before first signal of a second-signal case, so output fills
pub const FILL_WAIT: Duration = Duration::from_secs(2);
/// Gap between the two signals of a second-signal case
pub const SECOND_SIGNAL_GAP: Duration = Duration::from_millis(200);
/// Warning line of an error whose target may have changed
pub const UNCERTAIN_LINE: &str =
    "opi: warning: the target may have changed; check its state before going on";
/// Exit wait after stdout reader left, test bound not product timing
pub const END_BOUND: Duration = Duration::from_secs(2);
/// Scripted up channel 0 text, loaded on each RTT attach
pub const TICKS: &str = "tick 0\ntick 1\ntick 2\n";
/// Pipe close wait after exit
///
/// Longer means a started hub inherited and holds the pipes
const PIPE_BOUND: Duration = Duration::from_secs(5);

/// Variables removed from test run environment
const REMOVED: [&str; 8] = [
    "OPI_HUB_URL",
    "OPI_HUB_KEY_FILE",
    "OPI_CLIENT_ID",
    "OPI_HUB_DATA_DIR",
    "OPI_HUB_ENDPOINT",
    "OPI_HUB_LISTEN",
    "OPI_HUB_PORT",
    "OPI_SESSION",
];

/// Test directory root, env override, else system temp
pub fn test_dir() -> PathBuf {
    let dir = std::env::var_os("OPI_CLI_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every path under dir, at any depth, sorted
pub fn paths_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(paths_under(&path));
        }
        found.push(path);
    }
    found.sort();
    found
}

/// Fresh test directory, removed on drop
pub fn temp_dir() -> tempfile::TempDir {
    tempfile::tempdir_in(test_dir()).unwrap()
}

/// ELF with each name as an RTT control block object
pub fn elf_with(dir: &Path, file: &str, names: &[&str]) -> String {
    let symbols: Vec<_> = names
        .iter()
        .map(|&name| (name, CONTROL_BLOCK_ADDRESS, TEXT_SECTION))
        .collect();
    elf_with_symbols(dir, file, &symbols)
}

/// ELF with each name, address and section as a control block object
pub fn elf_with_symbols(dir: &Path, file: &str, symbols: &[(&str, u32, u16)]) -> String {
    let mut elf = TestElf::new();
    for &(name, address, section) in symbols {
        elf = elf.symbol(name, address, 1024, GLOBAL_OBJECT, section);
    }
    let path = dir.join(file);
    std::fs::write(&path, elf.bytes()).unwrap();
    path.to_str().unwrap().to_owned()
}

/// opi-hub folders of a data root, by the hub's own path rule
pub fn hub_paths(data: &Path) -> HubPaths {
    // Data root returns before host is read
    HubPaths::for_user(Some(data), &BTreeMap::new(), HostOs::Linux).unwrap()
}

/// opi-hub log folder of a data root
pub fn hub_log_dir(data: &Path) -> PathBuf {
    hub_paths(data).log_dir
}

/// Data folder with one session file, as a hub leaves it
pub fn data_with_session_file() -> tempfile::TempDir {
    let data = temp_dir();
    let sessions = hub_log_dir(data.path()).join(SESSIONS_DIR);
    std::fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join("1799990000000-sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e.jsonl");
    std::fs::copy("tests/fixtures/log-show-saved-lines.jsonl", &file).unwrap();
    // Stamp copy with now for 24 h scan window
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    data
}

/// diagnostics create to output with the given data folder
pub fn diagnostics_create(data: &Path, output: &Path, extra: &[&str]) -> Output {
    let mut args = vec![
        "diagnostics",
        "create",
        "--output",
        output.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    opi(&args, &[("OPI_HUB_DATA_DIR", data.to_str().unwrap())])
}

/// System-only search path with no hub binary on it
pub fn system_path() -> OsString {
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Path::new(&root).join("System32").into_os_string()
    } else {
        "/usr/bin:/bin".into()
    }
}

/// Run opi-cli sandboxed so it finds no hub and can start none
///
///   env: overrides of the sandbox variables
pub fn opi(args: &[&str], env: &[(&str, &str)]) -> Output {
    let data = temp_dir();
    let mut vars = vec![
        ("PATH".to_owned(), system_path()),
        ("OPI_HUB_DATA_DIR".to_owned(), data.path().into()),
    ];
    // A user for opi-cli to send, so the session golden masks it
    if env_user().is_none() {
        vars.push(("USER".to_owned(), TEST_USER.into()));
    }
    vars.extend(
        env.iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value))),
    );
    run(Path::new(env!("CARGO_BIN_EXE_opi")), args, &vars)
}

/// OS user name as opi-cli reads it, none when unset
pub fn env_user() -> Option<String> {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
}

/// Run program bounded, kill and panic past run or pipe bound
pub fn run(program: &Path, args: &[&str], vars: &[(String, OsString)]) -> Output {
    let child = command(program, args, vars).spawn().expect("opi runs");
    output_within(child, program, args)
}

/// Output of a started child, kill and panic past run or pipe bound
///
/// A pipe the caller took reads as empty
pub fn output_within(mut child: Child, program: &Path, args: &[&str]) -> Output {
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > RUN_BOUND {
            let _ = child.kill();
            panic!("{} {args:?} ran past {RUN_BOUND:?}", program.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let collect = |pipe: Option<mpsc::Receiver<Vec<u8>>>, name: &str| {
        pipe.map_or_else(Vec::new, |pipe| {
            pipe.recv_timeout(PIPE_BOUND).unwrap_or_else(|_| {
                panic!(
                    "{args:?}: {name} stayed open after opi-cli exited: a process it started holds it"
                )
            })
        })
    };
    Output {
        status,
        stdout: collect(stdout, "stdout"),
        stderr: collect(stderr, "stderr"),
    }
}

/// opi-cli command with own data directory, not spawned
pub fn opi_command(args: &[&str]) -> (Command, tempfile::TempDir) {
    let data = temp_dir();
    let vars = [("OPI_HUB_DATA_DIR".to_owned(), OsString::from(data.path()))];
    let command = command(Path::new(env!("CARGO_BIN_EXE_opi")), args, &vars);
    (command, data)
}

/// Stderr line of a run whose stdout is a full disk
#[cfg(target_os = "linux")]
pub const FULL_STDOUT_LINE: &str =
    "opi: error: cannot write stdout: No space left on device (os error 28)\n";

/// File whose every write finds the disk full
#[cfg(target_os = "linux")]
fn full_disk() -> std::fs::File {
    std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap()
}

/// Exit of opi-cli on a full disk, which stderr names once
#[cfg(target_os = "linux")]
pub async fn told_on_a_full_disk(args: &[&str]) -> Option<i32> {
    let (mut command, _data) = opi_command(args);
    let mut child = command.stdout(full_disk()).spawn().unwrap();
    let exit = ended_within(&mut child, LINE_BOUND, "opi on a full disk").await;
    let err = stderr_of(&mut child);
    assert_eq!(err.matches(FULL_STDOUT_LINE).count(), 1, "{args:?}: {err}");
    assert!(!err.contains("stdout_closed"), "{args:?}: {err}");
    exit
}

/// Exit of opi-cli that can write neither stdout nor stderr
#[cfg(target_os = "linux")]
pub async fn exit_with_both_streams_full(args: &[&str]) -> Option<i32> {
    let (mut command, _data) = opi_command(args);
    command.stdout(full_disk()).stderr(full_disk());
    let mut child = command.spawn().unwrap();
    ended_within(&mut child, LINE_BOUND, "opi on two full disks").await
}

/// Spawn opi-cli child with own data directory
pub fn spawn(args: &[&str]) -> (Child, tempfile::TempDir) {
    let (mut command, data) = opi_command(args);
    (command.spawn().unwrap(), data)
}

/// Wait until the child's pipe is full, then for its queue behind to fill
///
/// writer: the test's copy of the write end, dropped here so a read can end
#[cfg(target_os = "linux")]
pub async fn filled(writer: std::io::PipeWriter) {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;

    let started = Instant::now();
    // The write end polls ready while the pipe has room
    while poll(
        &mut [PollFd::new(writer.as_fd(), PollFlags::POLLOUT)],
        PollTimeout::ZERO,
    )
    .unwrap()
        > 0
    {
        assert!(started.elapsed() < LINE_BOUND, "the pipe never filled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(writer);
    tokio::time::sleep(FILL_WAIT).await;
}

/// Wait for the child to fill its pipe, no signal of a full one here
#[cfg(not(target_os = "linux"))]
pub async fn filled(writer: std::io::PipeWriter) {
    drop(writer);
    tokio::time::sleep(FILL_WAIT).await;
}

/// Child exit code within bound, else kill and fail
pub async fn ended_within(child: &mut Child, bound: Duration, what: &str) -> Option<i32> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if started.elapsed() > bound {
            // Kill only own child
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what} still ran {bound:?} later");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Ended child stderr
pub fn stderr_of(child: &mut Child) -> String {
    let mut text = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text
}

/// opi-cli run against a hub, until the session or the hub ends it
pub struct Running {
    pub child: Child,
    lines: mpsc::Receiver<String>,
    /// Every stdout line read so far
    seen: Vec<String>,
    _data: Option<tempfile::TempDir>,
}

impl Running {
    /// opi-cli with --hub url, then words
    pub fn start(url: &str, words: &[&str]) -> Self {
        Self::spawned(url, words, false)
    }

    /// As start, in its own process group, for an interrupt
    pub fn interruptible(url: &str, words: &[&str]) -> Self {
        Self::spawned(url, words, true)
    }

    fn spawned(url: &str, words: &[&str], group: bool) -> Self {
        let mut args = vec!["--hub", url];
        args.extend_from_slice(words);
        let (mut command, data) = opi_command(&args);
        if group {
            own_process_group(&mut command);
        }
        let child = command.stderr(Stdio::null()).spawn().unwrap();
        Self::holding(child, Some(data))
    }

    /// opi-cli the caller spawned, its stdout piped
    pub fn of(child: Child) -> Self {
        Self::holding(child, None)
    }

    fn holding(mut child: Child, data: Option<tempfile::TempDir>) -> Self {
        let lines = stdout_lines(child.stdout.take().unwrap());
        Self {
            child,
            lines,
            seen: Vec::new(),
            _data: data,
        }
    }

    /// Next stdout line holding text, bounded
    pub fn until(&mut self, text: &str) -> String {
        self.until_line(|line| line.contains(text))
    }

    /// Next stdout line that passes wanted, others skipped, bounded
    pub fn until_line(&mut self, wanted: impl Fn(&str) -> bool) -> String {
        self.within(LINE_BOUND, wanted)
            .unwrap_or_else(|| panic!("no wanted line: {:#?}", self.seen))
    }

    /// Next stdout line that passes wanted within bound, others skipped
    pub fn within(&mut self, bound: Duration, wanted: impl Fn(&str) -> bool) -> Option<String> {
        read_until(&self.lines, bound, wanted, &mut self.seen)
    }

    /// Next stdout line, bounded
    pub fn line(&mut self) -> String {
        self.until_line(|_| true)
    }

    /// Next stdout line as JSON, bounded
    pub fn json_line(&mut self) -> Value {
        serde_json::from_str(&self.line()).unwrap()
    }

    /// Ctrl-C or Ctrl-Break, see interrupt
    pub fn interrupt(&self) {
        interrupt(&self.child);
    }

    /// SIGTERM to the child
    #[cfg(unix)]
    pub fn terminate(&self) {
        terminate(&self.child);
    }

    /// Exit code once the child ends, bounded
    pub async fn exit(&mut self) -> Option<i32> {
        ended_within(&mut self.child, LINE_BOUND, "opi-cli").await
    }

    /// Signal sent, exit within the margin, then the last line as JSON
    pub async fn signalled(&mut self, signal: fn(&Child)) -> (Option<i32>, Value) {
        signal(&self.child);
        let exit = ended_within(&mut self.child, SIGNAL_MARGIN, "opi-cli").await;
        let (_, rest) = self.rest().await;
        let last = rest
            .last()
            .unwrap_or_else(|| panic!("no line: {:#?}", self.seen));
        (exit, serde_json::from_str(last).unwrap())
    }

    /// Lines left until stdout ends, then the exit code
    pub async fn rest(&mut self) -> (Option<i32>, Vec<String>) {
        let mut rest = Vec::new();
        loop {
            match self.lines.recv_timeout(LINE_BOUND) {
                Ok(line) => rest.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("opi-cli did not end: {rest:?}"),
            }
        }
        (self.exit().await, rest)
    }

    /// Exit code and all of stdout once the run ends by itself
    pub async fn ended(mut self) -> (Option<i32>, String) {
        let exit = ended_within(&mut self.child, RUN_BOUND, "opi-cli").await;
        while let Ok(line) = self.lines.recv_timeout(LINE_BOUND) {
            self.seen.push(line);
        }
        let mut text = self.seen.join("\n");
        text.push('\n');
        (exit, text)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Kill only own child
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Account state folder of every test child unless a test names one
pub fn account_state_dir() -> PathBuf {
    let dir = test_dir().join("opi-cli-account-state");
    // Owner-only, as opi-cli wants the folder of its saved pins
    opi_crash::create_private_dir(&dir).unwrap();
    dir
}

/// Registered key file of the hub in --hub, else in `OPI_HUB_URL`
fn registered_key(args: &[&str], vars: &[(String, OsString)]) -> Option<PathBuf> {
    let flag = args
        .windows(2)
        .find(|pair| pair[0] == "--hub")
        .map(|pair| pair[1].to_owned());
    let variable = vars
        .iter()
        .find(|(name, _)| name == "OPI_HUB_URL")
        .and_then(|(_, value)| value.to_str().map(str::to_owned));
    flag.or(variable).and_then(|url| hub::key_file_of(&url))
}

/// Build piped command with clean environment
pub fn command(program: &Path, args: &[&str], vars: &[(String, OsString)]) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in REMOVED {
        command.env_remove(name);
    }
    // Saved hub pins in a test folder, never the real one
    let state = account_state_dir();
    command
        .env("XDG_STATE_HOME", &state)
        .env("LOCALAPPDATA", &state);
    // Before the caller variables, so a key file a test sets wins
    if let Some(key_file) = registered_key(args, vars) {
        command.env("OPI_HUB_KEY_FILE", key_file);
    }
    for (name, value) in vars {
        command.env(name, value);
    }
    command
}

/// Terminal pair for a child stdin: test end, then child end
///
/// Close-on-exec copies, children of other tests inherit neither end
#[cfg(target_os = "linux")]
pub fn terminal_stdin() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    let terminal = nix::pty::openpty(None, None).unwrap();
    let leader = terminal.master.try_clone().unwrap();
    let follower = terminal.slave.try_clone().unwrap();
    drop(terminal);
    (leader, follower)
}

/// Command with piped stdin the test writes
pub fn command_with_stdin(program: &Path, args: &[&str], vars: &[(String, OsString)]) -> Command {
    let mut command = command(program, args, vars);
    command.stdin(Stdio::piped());
    command
}

/// Start child in its own process group so only it gets interrupt
#[cfg(windows)]
pub fn own_process_group(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
}

#[cfg(unix)]
pub fn own_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

/// Interrupt child process group
///
/// Ctrl-Break on Windows, only signal a new group takes, else SIGINT
#[cfg(windows)]
// Console control event is FFI
#[allow(unsafe_code)]
pub fn interrupt(child: &Child) {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    // SAFETY: integers only, group id is pid of own child group
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
    assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
}

#[cfg(unix)]
pub fn interrupt(child: &Child) {
    opi_spawn::signal_pid(child.id(), "INT").unwrap();
}

/// SIGTERM to the child, as a supervisor stops it
#[cfg(unix)]
pub fn terminate(child: &Child) {
    opi_spawn::signal_pid(child.id(), "TERM").unwrap();
}

/// Example binary built next to this test
pub fn example(name: &str) -> PathBuf {
    let deps = std::env::current_exe().unwrap();
    // Go from deps dir to examples dir
    let path = deps
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("examples")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert!(path.is_file(), "{} is not built", path.display());
    path
}

fn drain(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = sender.send(bytes);
    });
    receiver
}

/// Lines of a child stream, read on own thread
pub fn stdout_lines(stream: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    lines
}

/// Next line that passes wanted within bound, else the skipped lines
pub fn line_until(
    lines: &mpsc::Receiver<String>,
    bound: Duration,
    wanted: impl Fn(&str) -> bool,
) -> Result<String, Vec<String>> {
    let mut skipped = Vec::new();
    read_until(lines, bound, wanted, &mut skipped).ok_or(skipped)
}

/// Next line that passes wanted within bound
///
/// Every line read, the wanted one too, is added to read
fn read_until(
    lines: &mpsc::Receiver<String>,
    bound: Duration,
    wanted: impl Fn(&str) -> bool,
    read: &mut Vec<String>,
) -> Option<String> {
    let started = Instant::now();
    loop {
        let left = bound.saturating_sub(started.elapsed());
        let line = lines.recv_timeout(left).ok()?;
        read.push(line.clone());
        if wanted(&line) {
            return Some(line);
        }
    }
}

/// Last JSON document on stdout, after any event lines
pub fn last_document(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let last = stdout
        .lines()
        .last()
        .unwrap_or_else(|| panic!("no document: {output:?}"));
    let document: Value = serde_json::from_str(last).unwrap();
    assert_eq!(document["schema"], "opi-cli/1", "{document}");
    document
}

/// Own error name of the sole JSON document
pub fn error_name(output: &Output) -> Value {
    document(output)["error"]["name"].clone()
}

/// Sole JSON document on stdout
pub fn document(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "stdout is not one document: {output:?}");
    last_document(output)
}

/// JSON type name of a value
pub fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Shape of JSON values: member names and types, no values
///
/// Member some objects lack: name ends in ?
/// Scalar types at one place: sorted, joined with |
/// Array: one shape of all its elements, [] when none seen
/// Object or array beside another type: a one-of list
pub fn shape(values: &[Value]) -> Value {
    #[derive(Default)]
    struct Shape {
        scalars: std::collections::BTreeSet<&'static str>,
        /// Member shapes, true when some object lacked the member
        object: Option<std::collections::BTreeMap<String, (Shape, bool)>>,
        /// An array was seen here
        array: bool,
        /// Shape of all array elements, None when no element was seen
        elements: Option<Box<Shape>>,
    }

    fn add(shape: &mut Shape, value: &Value) {
        match value {
            Value::Array(items) => {
                shape.array = true;
                for item in items {
                    add(shape.elements.get_or_insert_with(Box::default), item);
                }
            }
            Value::Object(members) => {
                let first = shape.object.is_none();
                let known = shape.object.get_or_insert_with(Default::default);
                for (name, (_, optional)) in known.iter_mut() {
                    if !members.contains_key(name) {
                        *optional = true;
                    }
                }
                for (name, member) in members {
                    let entry = known
                        .entry(name.clone())
                        .or_insert_with(|| (Shape::default(), !first));
                    add(&mut entry.0, member);
                }
            }
            scalar => {
                shape.scalars.insert(type_name(scalar));
            }
        }
    }

    fn render(shape: &Shape) -> Value {
        let mut kinds = Vec::new();
        if !shape.scalars.is_empty() {
            let names: Vec<&str> = shape.scalars.iter().copied().collect();
            kinds.push(Value::String(names.join("|")));
        }
        if let Some(members) = &shape.object {
            let rendered = members
                .iter()
                .map(|(name, (member, optional))| {
                    let name = if *optional {
                        format!("{name}?")
                    } else {
                        name.clone()
                    };
                    (name, render(member))
                })
                .collect();
            kinds.push(Value::Object(rendered));
        }
        if shape.array {
            kinds.push(Value::Array(
                shape
                    .elements
                    .iter()
                    .map(|element| render(element))
                    .collect(),
            ));
        }
        match kinds.len() {
            1 => kinds.remove(0),
            _ => serde_json::json!({ "one of": kinds }),
        }
    }

    let mut merged = Shape::default();
    for value in values {
        add(&mut merged, value);
    }
    render(&merged)
}

/// Root of opi-hub dev-dependency checkout
pub fn hub_checkout() -> PathBuf {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1", "--locked"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo metadata runs");
    assert!(output.status.success(), "cargo metadata failed");
    let metadata: Value = serde_json::from_slice(&output.stdout).unwrap();
    let manifest = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["name"] == "opi-hub")
        .and_then(|package| package["manifest_path"].as_str())
        .expect("opi-hub is a dev-dependency");
    // Manifest sits three levels below checkout
    PathBuf::from(manifest)
        .ancestors()
        .nth(3)
        .unwrap()
        .to_path_buf()
}

/// Path from required env variable
pub fn required(name: &str, what: &str) -> PathBuf {
    std::env::var_os(name).map_or_else(|| panic!("{name} must point to {what}"), PathBuf::from)
}

/// Wait until the worker command log has a line starting with tag
pub async fn logged(log: &Path, tag: &str) {
    let started = Instant::now();
    while !hub::log_lines(log).iter().any(|line| line.starts_with(tag)) {
        assert!(started.elapsed() < LINE_BOUND, "{tag} never logged");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Flash program the scripted worker holds before its safe point
pub struct HeldFlash {
    pub hub: opi_hub::HubServerTask,
    pub url: String,
    pub id: opi_protocol::SessionId,
    pub log: PathBuf,
    release: PathBuf,
    run: tokio::task::JoinHandle<Output>,
    _dir: tempfile::TempDir,
}

impl HeldFlash {
    /// opi-hub opted in or plain, one free session, flash by an opi-cli
    /// run named name, back once the worker holds it
    pub async fn start(name: &str, opted_in: bool) -> Self {
        let dir = temp_dir();
        let log = dir.path().join("commands.log");
        let release = dir.path().join("release");
        let args = [
            "hold-before-safe-point",
            "--release",
            release.to_str().unwrap(),
            "--command-log",
            log.to_str().unwrap(),
        ];
        let hub = if opted_in {
            hub::opted_in_hub(&args).await
        } else {
            hub::hub(&args).await
        };
        let url = hub::url_of(&hub);
        let id = hub::unowned_session(&url, hub::TARGET, None, true).await;
        let image = hub::image(dir.path());
        // Accept failed check of unnamed scripted silicon
        let file = image.to_str().unwrap();
        let words: Vec<String> = [
            "--client-id",
            name,
            "--json",
            "flash",
            "program",
            file,
            "--base-address",
            hub::FLASH,
            "--yes",
        ]
        .map(str::to_owned)
        .to_vec();
        let at = url.clone();
        let run = tokio::spawn(async move {
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            hub::opi_at(&at, &words).await
        });
        logged(&log, "flash_program").await;
        Self {
            hub,
            url,
            id,
            log,
            release,
            run,
            _dir: dir,
        }
    }

    /// Release the flash, output of its opi-cli run once it ends, bounded
    pub async fn finish(&mut self) -> Output {
        std::fs::write(&self.release, b"").unwrap();
        tokio::time::timeout(LINE_BOUND, &mut self.run)
            .await
            .expect("opi flash program ended")
            .unwrap()
    }
}
