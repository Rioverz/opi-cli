//! Find, start and stop opi-hub

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use opi_client::{AccessError, Client, ClientError, KEY_FILE_VARIABLE, Options};
use opi_protocol::{DiscoveryRecord, HostOs, HubBounds, HubPaths, HubStatus, OPERATOR_TOKEN_FILE};
use serde_json::json;
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

use crate::confirm::Confirm;
use crate::output::{Failure, Rendered};
use crate::{Environment, override_url};

/// opi-hub start wait, measured 2.4 s release and 6.3 s debug
///
/// Past it the hub keeps starting
pub const HUB_START_TIMEOUT: Duration = Duration::from_secs(10);
/// Record removal after shutdown returns plus one poll
///
/// Measured p99 under 2 ms on Linux and Windows
pub(crate) const STOP_EXIT_MARGIN: Duration = Duration::from_secs(1);
/// Killed hub process gone, the OS removing it
///
/// Measured p99 under 20 ms on Linux and Windows
pub(crate) const HUB_KILL_WAIT: Duration = Duration::from_secs(1);
/// opi-hub start time slack, OS reports whole seconds
pub const START_TIME_SLACK: Duration = Duration::from_secs(5);
/// Started hub output log
pub const HUB_OUTPUT_LOG: &str = "hub-output.log";
/// opi-hub lock file name, not exported by opi-protocol
pub const HUB_LOCK_FILE: &str = "hub.lock";
/// Start Lock
pub const START_LOCK_FILE: &str = "opi-cli-start.lock";
const POLL: Duration = Duration::from_millis(100);
/// Variable the hub's Linux run folder rule reads first
const RUNTIME_DIR_VARIABLE: &str = "XDG_RUNTIME_DIR";

/// Most bytes of hub output read back when a started hub exits
const OUTPUT_TAIL_BYTES: u64 = 4096;

/// The hub start flag, spelled as the opi-hub argument parse has it
pub(crate) const UNATTENDED_TAKEOVER_FLAG: &str = "--allow-unattended-takeover";

/// opi-hub flags passed only when this command starts the hub
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartFlags {
    pub log_values: bool,
    pub allow_unattended_takeover: bool,
}

/// May start a hub
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Never,
    IfNone(StartFlags),
}

/// Connection to a hub that answered status
#[derive(Debug)]
pub struct Connected {
    pub client: Client,
    pub found: Found,
    /// Key the connect used, a later dial uses it again
    pub dial: Dial,
    /// Operator token a forced stop sends (read only by `--force`)
    pub operator_token: Option<String>,
}

/// How opi-hub was found
#[derive(Debug)]
pub enum Found {
    /// Override from hub flag or environment
    Override(String),
    /// Discovery file, started set when this opi-cli started the hub
    Discovered {
        record: DiscoveryRecord,
        paths: HubPaths,
        started: bool,
    },
}

impl Found {
    pub fn endpoint(&self) -> &str {
        match self {
            Self::Override(url) => url,
            Self::Discovered { record, .. } => &record.endpoint,
        }
    }
}

/// opi-hub URL and the key a dial checks its listener against
#[derive(Debug, Clone)]
pub enum Dial {
    /// Key file named by path, a pin saved for it wins
    KeyFile {
        url: String,
        key_file: PathBuf,
        pin_store: PathBuf,
    },
    /// The key a hub of this account wrote in its run folder
    RunFolder { url: String, run_dir: PathBuf },
}

impl Dial {
    pub fn url(&self) -> &str {
        match self {
            Self::KeyFile { url, .. } | Self::RunFolder { url, .. } => url,
        }
    }

    /// Connect, the listener first proving it holds the key
    pub async fn open(&self, options: Options) -> Result<Client, ClientError> {
        match self {
            Self::KeyFile {
                url,
                key_file,
                pin_store,
            } => {
                Box::pin(opi_client::connect_key_file_with_pins(
                    url, key_file, pin_store, options,
                ))
                .await
            }
            Self::RunFolder { url, run_dir } => {
                Box::pin(opi_client::connect_pinned(url, run_dir, options)).await
            }
        }
    }
}

/// Dial of a named hub, None when the hub is to be discovered
///
/// A key file names no hub on its own, so it needs a URL
pub(crate) fn dial(environment: &Environment, flag: Option<&str>) -> Result<Option<Dial>, Failure> {
    let key_file = var(&environment.vars, KEY_FILE_VARIABLE)
        .filter(|value| !value.to_string_lossy().trim().is_empty())
        .map(PathBuf::from);
    match (key_file, override_url(flag, environment)) {
        (Some(key_file), Some(url)) => {
            let pin_store = HubPaths::default_state_dir(&environment.vars, HostOs::current())
                .map_err(|error| Failure::no_user_directory(&error.to_string()))?;
            Ok(Some(Dial::KeyFile {
                url,
                key_file,
                pin_store: std::path::absolute(&pin_store).unwrap_or(pin_store),
            }))
        }
        (Some(_), None) => Err(Failure::usage(
            "OPI_HUB_KEY_FILE holds the key of one opi-hub: name that hub with --hub or OPI_HUB_URL",
        )),
        (None, Some(url)) => Ok(Some(Dial::RunFolder {
            url,
            run_dir: hub_paths(environment)?.run_dir,
        })),
        (None, None) => Ok(None),
    }
}

/// Dial of a discovered hub, the key in the run folder of its record
fn discovered_dial(record: &DiscoveryRecord, paths: &HubPaths) -> Dial {
    Dial::RunFolder {
        url: record.endpoint.clone(),
        run_dir: paths.run_dir.clone(),
    }
}

/// Listener that fails the key or API check: not a silent hub
///
/// An access error that proved a key, not a no-TLS listener
/// Or a hub of another Hub API, which must not be replaced
pub(crate) fn fails_the_hub_check(error: &ClientError) -> bool {
    match error {
        ClientError::Access(access) => match access {
            AccessError::NoSecureConnection { .. } => false,
            AccessError::Unreadable { .. }
            | AccessError::Unsafe { .. }
            | AccessError::Refused { .. }
            | AccessError::NotTheHub { .. }
            | AccessError::NamedUnsafe { .. }
            | AccessError::OtherOwner { .. }
            | AccessError::NamedRefused { .. }
            | AccessError::SavedPinMismatch { .. }
            | AccessError::TrustMismatch { .. }
            | AccessError::PinStore { .. }
            | AccessError::CertUnusable { .. } => true,
        },
        ClientError::Incompatible { .. } => true,
        ClientError::Hub { .. }
        | ClientError::Transport(_)
        | ClientError::Closed
        | ClientError::HubStopped(_)
        | ClientError::Timeout => false,
    }
}

/// Absolute opi-hub run and log directories by opi-hub rule
pub fn hub_paths(environment: &Environment) -> Result<HubPaths, Failure> {
    let data_dir = data_dir(&environment.vars);
    let paths = HubPaths::for_user(data_dir.as_deref(), &environment.vars, HostOs::current())
        .map_err(|error| Failure::no_user_directory(&error.to_string()))?;
    let absolute = |path: PathBuf| std::path::absolute(&path).unwrap_or(path);
    Ok(HubPaths {
        run_dir: absolute(paths.run_dir),
        log_dir: absolute(paths.log_dir),
    })
}

/// Run folders to look in: this shell's, then the one a hub started
/// without `XDG_RUNTIME_DIR` (such as a cron job or a system service) records in, if it differs
pub(crate) fn run_folders(
    environment: &Environment,
) -> Result<(HubPaths, Option<HubPaths>), Failure> {
    let primary = hub_paths(environment)?;
    let mut without_runtime = environment.clone();
    without_runtime.vars.remove(RUNTIME_DIR_VARIABLE);
    let fallback = hub_paths(&without_runtime)?;
    Ok(if fallback.run_dir == primary.run_dir {
        (primary, None)
    } else {
        (primary, Some(fallback))
    })
}

/// Absolute opi-hub state folder by hub rule, kept across hub runs
pub(crate) fn state_dir(environment: &Environment) -> Result<PathBuf, Failure> {
    let data_dir = data_dir(&environment.vars);
    let dir = HubPaths::state_dir(data_dir.as_deref(), &environment.vars, HostOs::current())
        .map_err(|error| Failure::no_user_directory(&error.to_string()))?;
    Ok(std::path::absolute(&dir).unwrap_or(dir))
}

fn data_dir(vars: &BTreeMap<String, OsString>) -> Option<PathBuf> {
    var(vars, "OPI_HUB_DATA_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Environment variable, any case on Windows
pub(crate) fn var<'a>(vars: &'a BTreeMap<String, OsString>, name: &str) -> Option<&'a OsString> {
    vars.get(name).or_else(|| {
        cfg!(windows)
            .then(|| vars.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)))
            .flatten()
            .map(|(_, value)| value)
    })
}

/// Connect to override or discovered hub
///
/// Starts a hub if allowed, no override and none answers
pub async fn connect(
    environment: &Environment,
    flag: Option<&str>,
    options: &Options,
    start: Start,
) -> Result<Connected, Failure> {
    if let Some(dial) = dial(environment, flag)? {
        let client = dial
            .open(options.clone())
            .await
            .map_err(|error| Failure::connect(dial.url(), &error))?;
        return Ok(Connected {
            client,
            found: Found::Override(dial.url().to_owned()),
            dial,
            operator_token: None,
        });
    }
    let (paths, fallback) = run_folders(environment)?;
    let record = read_record(&paths);
    // Why the recorded hub did not answer, for the failure text
    let why = match &record {
        Some(record) => match answering_record(record, &paths, options).await? {
            Ok(client) => return Ok(found(client, record.clone(), paths, false)),
            Err(why) => why,
        },
        None => String::new(),
    };
    // A hub of the other folder answers: use it, never start a second
    if let Some(other) = fallback
        && let Some(other_record) = read_record(&other)
        && let Ok(client) = answering_record(&other_record, &other, options).await?
    {
        return Ok(found(client, other_record, other, false));
    }
    match start {
        Start::Never => Err(match record {
            Some(record) => Failure::not_answering(&paths.discovery_path(), &record, &why),
            None => Failure::hub_not_running(),
        }),
        Start::IfNone(flags) => {
            start_hub(environment, paths, options, record.as_ref(), flags).await
        }
    }
}

/// Discovery record if file reads
pub fn read_record(paths: &HubPaths) -> Option<DiscoveryRecord> {
    let text = std::fs::read(paths.discovery_path()).ok()?;
    serde_json::from_slice(&text).ok()
}

/// Answering hub of a discovery record, else why it is silent
///
/// Failed check names the endpoint and the record, a gone hub can leave one
async fn answering_record(
    record: &DiscoveryRecord,
    paths: &HubPaths,
    options: &Options,
) -> Result<Result<Client, String>, Failure> {
    answering(&discovered_dial(record, paths), options)
        .await
        .map_err(|error| record_failure(record, paths, &error))
}

/// Failure of a recorded listener, naming the record
///
/// A hub of another Hub API is running, so no "delete that file"
fn record_failure(record: &DiscoveryRecord, paths: &HubPaths, error: &ClientError) -> Failure {
    if let ClientError::Incompatible { api_version, .. } = error {
        return Failure::incompatible(&record.endpoint, Some(record.pid), api_version);
    }
    let mut failure = Failure::connect(&record.endpoint, error);
    failure.message = format!(
        "{}; the discovery record {} names this listener: if no opi-hub is running, delete \
         that file",
        failure.message,
        paths.discovery_path().display()
    );
    failure
}

/// Client if a hub answers, else why it is silent
///
/// An error if the listener fails the hub check
async fn answering(dial: &Dial, options: &Options) -> Result<Result<Client, String>, ClientError> {
    let client = match dial.open(options.clone()).await {
        Ok(client) => client,
        Err(error) if fails_the_hub_check(&error) => return Err(error),
        // Its own text gives advice for another case, so only its cause
        Err(ClientError::Access(AccessError::NoSecureConnection { source, .. })) => {
            return Ok(Err(format!("no secure connection: {source}")));
        }
        Err(error) => return Ok(Err(error.to_string())),
    };
    match client.call::<HubStatus>(()).await {
        Ok(_) => Ok(Ok(client)),
        Err(error) => {
            client.close().await;
            Ok(Err(format!("hub.status failed: {error}")))
        }
    }
}

/// Recorded hub that answers, skipping record already found silent
async fn discovered(
    paths: &HubPaths,
    options: &Options,
    unanswered: Option<&DiscoveryRecord>,
) -> Result<Option<(Client, DiscoveryRecord)>, Failure> {
    let Some(record) = read_record(paths) else {
        return Ok(None);
    };
    if unanswered == Some(&record) {
        return Ok(None);
    }
    let answered = answering_record(&record, paths, options).await?.ok();
    Ok(answered.map(|client| (client, record)))
}

/// opi-hub program next to opi executable, else first on PATH
pub fn hub_program(exe_dir: Option<&Path>, path: Option<&OsStr>) -> Option<PathBuf> {
    let name = format!("opi-hub{}", std::env::consts::EXE_SUFFIX);
    let on_path: Vec<PathBuf> = path
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default();
    exe_dir
        .map(Path::to_path_buf)
        .into_iter()
        .chain(on_path)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
}

/// opi-hub program a start runs
pub fn find_hub(environment: &Environment) -> Option<PathBuf> {
    hub_program(
        environment.exe_dir.as_deref(),
        var(&environment.vars, "PATH").map(OsString::as_os_str),
    )
}

async fn start_hub(
    environment: &Environment,
    paths: HubPaths,
    options: &Options,
    unanswered: Option<&DiscoveryRecord>,
    flags: StartFlags,
) -> Result<Connected, Failure> {
    let program = find_hub(environment).ok_or_else(Failure::hub_program_not_found)?;
    let deadline = Instant::now() + HUB_START_TIMEOUT;
    let Some(_lock) = start_lock(&paths.run_dir, deadline)
        .await
        .map_err(|error| Failure::cannot_start(&program, &error))?
    else {
        return Err(Failure::still_starting(&paths.log_dir));
    };
    // Check for opi-hub started while waiting for lock
    if let Some((client, record)) = discovered(&paths, options, unanswered).await? {
        return Ok(found(client, record, paths, false));
    }
    // Output log is appended to, so read back only what this start wrote
    let output_log = paths.log_dir.join(HUB_OUTPUT_LOG);
    let output_start = std::fs::metadata(&output_log).map_or(0, |metadata| metadata.len());
    let mut child = spawn(&program, &paths, &environment.vars, flags)
        .map_err(|error| Failure::cannot_start(&program, &error))?;
    loop {
        // A failed check ends the start, the child left running
        if let Some((client, record)) = discovered(&paths, options, unanswered).await? {
            let started = record.pid == child.id();
            return Ok(found(client, record, paths, started));
        }
        if let Ok(Some(status)) = child.try_wait() {
            // Check for any hub, the silent one may answer by now
            if let Some((client, record)) = discovered(&paths, options, None).await? {
                return Ok(found(client, record, paths, false));
            }
            return Err(Failure::hub_exited(
                &status.to_string(),
                &paths.log_dir,
                &output_since(&output_log, output_start),
            ));
        }
        if Instant::now() >= deadline {
            // Leave child running so next command finds opi-hub
            return Err(Failure::still_starting(&paths.log_dir));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// End of a file from an offset, at most `OUTPUT_TAIL_BYTES`
///
/// Empty when the file cannot be read; the first line of a cut window is
/// dropped, bytes that are not UTF-8 are replaced
pub(crate) fn output_since(path: &Path, offset: u64) -> String {
    let read = || -> io::Result<String> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        let start = offset.max(length.saturating_sub(OUTPUT_TAIL_BYTES));
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(OUTPUT_TAIL_BYTES).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        Ok(if start > offset {
            text.split_once('\n')
                .map_or_else(String::new, |(_, rest)| rest.to_owned())
        } else {
            text.into_owned()
        })
    };
    read().unwrap_or_default()
}

fn found(client: Client, record: DiscoveryRecord, paths: HubPaths, started: bool) -> Connected {
    Connected {
        client,
        dial: discovered_dial(&record, &paths),
        found: Found::Discovered {
            record,
            paths,
            started,
        },
        operator_token: None,
    }
}

/// Take start lock, None when held elsewhere past deadline
async fn start_lock(run_dir: &Path, deadline: Instant) -> io::Result<Option<File>> {
    std::fs::create_dir_all(run_dir)?;
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(run_dir.join(START_LOCK_FILE))?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Spawn opi-hub detached with output appended to log
fn spawn(
    program: &Path,
    paths: &HubPaths,
    vars: &BTreeMap<String, OsString>,
    flags: StartFlags,
) -> io::Result<Child> {
    std::fs::create_dir_all(&paths.log_dir)?;
    let output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log_dir.join(HUB_OUTPUT_LOG))?;
    let mut command = std::process::Command::new(program);
    command
        .current_dir(&paths.run_dir)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output);
    if flags.log_values {
        command.arg("--log-values");
    }
    if flags.allow_unattended_takeover {
        command.arg(UNATTENDED_TAKEOVER_FLAG);
    }
    if let Some(data_dir) = data_dir(vars) {
        command.env("OPI_HUB_DATA_DIR", std::path::absolute(&data_dir)?);
    }
    detach(&mut command)?;
    command.spawn()
}

#[cfg(windows)]
fn detach(command: &mut std::process::Command) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    // No console, own process group so Ctrl-C does not reach it
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    keep_own_stdio()
}

/// Make own stdio not inheritable, else hub holds piped output open
///
/// Remove once std inherit handles is stable, Rust issue 146407
/// Later child sharing opi-cli stdio must make it inheritable again
/// Null handle skipped, any other failure fails the start
#[cfg(windows)]
#[allow(unsafe_code)]
fn keep_own_stdio() -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if handle.is_null() {
            continue;
        }
        // SAFETY: own non-null std handle, only inherit flag cleared
        let ok = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        if ok == 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "cannot keep opi-cli's standard handles from opi-hub \
                     (SetHandleInformation: {error}); the hub would hold opi-cli's output open"
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "same signature as Windows detach, which can fail"
)]
fn detach(command: &mut std::process::Command) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    // Own process group so Ctrl-C does not reach it
    command.process_group(0);
    Ok(())
}

/// opi-hub stop wait, the hub own stop bound plus the exit margin
pub fn hub_stop_wait() -> Duration {
    HubBounds::FROZEN.stop_bound() + STOP_EXIT_MARGIN
}

/// Wait until opi-hub removes its discovery record
pub async fn wait_gone(paths: &HubPaths, record: &DiscoveryRecord) -> Result<(), Failure> {
    let wait = hub_stop_wait();
    let deadline = Instant::now() + wait;
    while read_record(paths).as_ref() == Some(record) {
        if Instant::now() >= deadline {
            return Err(Failure::record_left(&record.endpoint, &paths.log_dir, wait));
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

/// OS process info
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub name: String,
    /// Start time in Unix seconds
    pub start_time_s: u64,
}

/// Check process is the recorded hub by image name and start time
///
/// Start time rules out a reused pid
pub fn same_hub(record: &DiscoveryRecord, process: &ProcessInfo) -> Result<(), String> {
    let name = process.name.to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    if stem != "opi-hub" {
        return Err(format!(
            "pid {} is {}, not opi-hub",
            record.pid, process.name
        ));
    }
    let started_ms = process.start_time_s.saturating_mul(1000);
    let apart = u128::from(record.started_at_ms.abs_diff(started_ms));
    if apart > START_TIME_SLACK.as_millis() {
        return Err(format!(
            "pid {} started at {started_ms} ms, but the record says {} ms",
            record.pid, record.started_at_ms
        ));
    }
    Ok(())
}

/// Recorded pid as read: gone false, the hub true, else not the hub
pub(crate) fn recorded_hub(
    record: &DiscoveryRecord,
    process: Option<ProcessInfo>,
) -> Result<bool, Failure> {
    let Some(process) = process else {
        return Ok(false);
    };
    same_hub(record, &process).map_err(|reason| Failure::not_the_hub(&reason))?;
    Ok(true)
}

pub(crate) fn process_info(system: &mut System, pid: Pid) -> Option<ProcessInfo> {
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    let process = system.process(pid)?;
    // Zombie counts as ended
    if process.status() == ProcessStatus::Zombie {
        return None;
    }
    Some(ProcessInfo {
        name: process.name().to_string_lossy().into_owned(),
        start_time_s: process.start_time(),
    })
}

/// Outcome of a forced stop
#[derive(Debug)]
pub enum Forced {
    /// Recorded hub answers, the caller stops it through shutdown
    Answering(Box<Connected>),
    /// Silent opi-hub ended, or only its stale files were left
    Ended(Rendered),
}

/// Force stop a silent or incompatible recorded hub after y/N
///
/// Then removes its stale lock and discovery files
/// An answering hub is handed back unstopped
pub async fn force_stop(
    environment: &Environment,
    flag: Option<&str>,
    options: &Options,
    confirm: &Confirm,
) -> Result<Forced, Failure> {
    if override_url(flag, environment).is_some() {
        return Err(Failure::usage(
            "--force ends opi-hub in the discovery file; it does not take --hub or OPI_HUB_URL",
        ));
    }
    let (primary, fallback) = run_folders(environment)?;
    let (paths, record) = std::iter::once(&primary)
        .chain(&fallback)
        .find_map(|paths| read_record(paths).map(|record| (paths.clone(), record)))
        .ok_or_else(|| Failure::no_record(&primary.discovery_path()))?;
    // Failed key check: not this hub, nothing asked or ended
    // Another Hub API: ended after y/N like a silent hub
    let incompatible = match answering(&discovered_dial(&record, &paths), options).await {
        Ok(Ok(client)) => {
            let operator_token = operator_token(&paths);
            let mut connected = found(client, record, paths, false);
            connected.operator_token = operator_token;
            return Ok(Forced::Answering(Box::new(connected)));
        }
        Ok(Err(_)) => false,
        Err(ClientError::Incompatible { .. }) => true,
        Err(error) => return Err(record_failure(&record, &paths, &error)),
    };
    let state = if incompatible {
        "speaks another Hub API"
    } else {
        "does not answer"
    };
    let mut system = System::new();
    let pid = Pid::from_u32(record.pid);
    // Not its pid: a silent hub may have ended, an incompatible one runs
    let refused = |failure: Failure| {
        if incompatible {
            failure.with_end_by_hand_step(&record.endpoint)
        } else {
            failure.with_delete_step(&paths.discovery_path())
        }
    };
    let killed = if recorded_hub(&record, process_info(&mut system, pid)).map_err(refused)? {
        confirm
            .ask(
                &format!(
                    "opi-hub pid {} {state} at {}. Its sessions end, and a flash it runs \
                     is cut; the next opi-hub reports that probe and target flash-uncertain.",
                    record.pid, record.endpoint
                ),
                "End it? [y/N] ",
            )
            .await?;
        // Read again: the hub may have ended or its pid been reused
        recorded_hub(&record, process_info(&mut system, pid)).map_err(refused)?
            && kill(&mut system, pid, &record, &paths).await?
    } else if incompatible {
        // It just answered, so its files are in use
        return Err(refused(Failure::not_the_hub(&format!(
            "pid {} is not visible here",
            record.pid
        ))));
    } else {
        // Process gone or zombie, only files left
        false
    };
    let removed = remove_stale_files(&paths, &record);
    let human = if killed {
        let state = if incompatible {
            "spoke another Hub API"
        } else {
            "did not answer"
        };
        format!(
            "ended opi-hub pid {} (it {state} at {})\n",
            record.pid, record.endpoint
        )
    } else {
        format!(
            "opi-hub pid {} was no longer running; removed its stale files\n",
            record.pid
        )
    };
    Ok(Forced::Ended(Rendered {
        json: json!({
            "endpoint": record.endpoint,
            "pid": record.pid,
            "killed": killed,
            "removed": removed,
        }),
        human,
    }))
}

/// Kill the hub and wait until it is gone: whether the kill was sent
pub(crate) async fn kill(
    system: &mut System,
    pid: Pid,
    record: &DiscoveryRecord,
    paths: &HubPaths,
) -> Result<bool, Failure> {
    let ended = system.process(pid).is_some_and(sysinfo::Process::kill);
    let deadline = Instant::now() + HUB_KILL_WAIT;
    while ended && process_info(system, pid).is_some() {
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(POLL).await;
    }
    if process_info(system, pid).is_some() {
        return Err(kill_left(ended, record, &paths.log_dir));
    }
    Ok(ended)
}

/// opi-hub left after its kill: the kill wait if sent, else the pid
pub(crate) fn kill_left(sent: bool, record: &DiscoveryRecord, log_dir: &Path) -> Failure {
    if sent {
        Failure::still_running(&record.endpoint, log_dir, HUB_KILL_WAIT)
    } else {
        Failure::kill_not_sent(&record.endpoint, record.pid, log_dir)
    }
}

/// Operator token of the hub in `paths` for a forced stop
///
/// Unread: says so, the hub then forces only for the flash holder
fn operator_token(paths: &HubPaths) -> Option<String> {
    match opi_client::read_operator_token(&paths.run_dir) {
        Ok(token) => Some(token),
        Err(unread) => {
            let note = format!(
                "opi: no operator token at {} ({}); opi-hub will force only if this client holds \
                 every started flash\n",
                unread.path.display(),
                unread.source
            );
            // Before any prompt (stderr closed: the stop still goes on)
            let _ = io::Write::write_all(&mut io::stderr(), note.as_bytes());
            None
        }
    }
}

/// Remove stale discovery, token and lock files, newer hub files stay
fn remove_stale_files(paths: &HubPaths, record: &DiscoveryRecord) -> Vec<String> {
    let mut removed = Vec::new();
    let discovery = paths.discovery_path();
    let matched = read_record(paths).as_ref() == Some(record);
    if matched && std::fs::remove_file(&discovery).is_ok() {
        removed.push(discovery.display().to_string());
    }
    // Token of the same hub (its discovery record matched)
    let token = paths.run_dir.join(OPERATOR_TOKEN_FILE);
    if matched && std::fs::remove_file(&token).is_ok() {
        removed.push(token.display().to_string());
    }
    let lock = paths.run_dir.join(HUB_LOCK_FILE);
    let owner = format!("{} ", record.pid);
    if std::fs::read_to_string(&lock).is_ok_and(|text| text.starts_with(&owner))
        && std::fs::remove_file(&lock).is_ok()
    {
        removed.push(lock.display().to_string());
    }
    removed
}
