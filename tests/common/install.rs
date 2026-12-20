//! Test install folder with opi-cli and opi-hub, ends its processes

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sysinfo::{
    Pid, Process, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind,
};
use tempfile::TempDir;

use super::{example, required, run, system_path, test_dir};

const EXE: &str = std::env::consts::EXE_SUFFIX;

/// Wait for a just-copied program to stop being busy for exec
const BUSY_BOUND: Duration = Duration::from_secs(5);
/// Longest wait for killed test processes to be gone
const KILL_BOUND: Duration = Duration::from_secs(1);
/// Pause between looks at killed processes
const KILL_POLL: Duration = Duration::from_millis(20);
/// Start of a test folder name, then the test process id
const FOLDER_PREFIX: &str = "hub-life-";

/// opi-hub kind in test directory
#[derive(Clone, Copy)]
pub enum Hub {
    /// Real hub with scripted worker
    Real,
    /// Fake hub example in given mode
    Fake(&'static str),
}

/// Test install dir named for this test process
///
/// Ends its processes on drop
/// A later run sweeps it if this run is killed
pub struct Install {
    pub dir: TempDir,
    pub data: PathBuf,
    pub vars: Vec<(String, OsString)>,
    /// Programs started by test, waited on drop
    pub launched: Mutex<Vec<Child>>,
}

impl Install {
    pub fn new(hub: Hub) -> Self {
        sweep_dead_runs();
        Self::named(hub, std::process::id())
    }

    /// Install in a folder named for the given process id
    pub fn named(hub: Hub, owner: u32) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(&format!("{FOLDER_PREFIX}{owner}-"))
            .tempdir_in(test_dir())
            .unwrap();
        let bin = |name: &str| dir.path().join(format!("{name}{EXE}"));
        std::fs::copy(env!("CARGO_BIN_EXE_opi"), bin("opi")).unwrap();
        match hub {
            Hub::Real => {
                let opi_hub = required("OPI_HUB_BIN", "opi-hub built at the pinned opi-hub commit");
                let worker = required(
                    "OPI_SCRIPTED_WORKER",
                    "the opi-scripted-worker built at the pinned opi-hub commit",
                );
                std::fs::copy(opi_hub, bin("opi-hub")).unwrap();
                std::fs::copy(worker, bin("opi-probe-rs-worker")).unwrap();
            }
            Hub::Fake(_) => {
                std::fs::copy(example("fake_hub"), bin("opi-hub")).unwrap();
            }
        }
        let data = dir.path().join("data");
        let user_targets = dir.path().join("user-targets");
        std::fs::create_dir(&user_targets).unwrap();
        let mut vars = vec![
            ("PATH".to_owned(), system_path()),
            ("OPI_HUB_DATA_DIR".to_owned(), data.clone().into()),
            ("OPI_HUB_USER_TARGET_DIR".to_owned(), user_targets.into()),
        ];
        if let Hub::Fake(mode) = hub {
            vars.push(("OPI_FAKE_HUB".to_owned(), mode.into()));
        }
        Self {
            dir,
            data,
            vars,
            launched: Mutex::new(Vec::new()),
        }
    }

    pub fn program(&self, name: &str) -> PathBuf {
        self.dir.path().join(format!("{name}{EXE}"))
    }

    /// Run installed opi-cli with opi-hub beside it
    pub fn opi(&self, args: &[&str]) -> Output {
        run(&self.program("opi"), args, &self.vars)
    }

    pub fn opi_with(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut vars = self.vars.clone();
        vars.extend(
            extra
                .iter()
                .map(|(name, value)| ((*name).to_owned(), OsString::from(value))),
        );
        run(&self.program("opi"), args, &vars)
    }

    /// Launch program directly, not via opi-cli
    pub fn launch(&self, name: &str, extra: &[(&str, &str)]) {
        let mut command = std::process::Command::new(self.program(name));
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (variable, value) in &self.vars {
            command.env(variable, value);
        }
        for (variable, value) in extra {
            command.env(variable, value);
        }
        let child = spawn_fresh(&mut command);
        self.launched.lock().unwrap().push(child);
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let mut system = System::new();
        system.refresh_processes(ProcessesToUpdate::All, true);
        end_processes(&system, self.dir.path());
        for child in self.launched.get_mut().unwrap() {
            let _ = child.wait();
        }
    }
}

/// End the processes and folders of killed test runs
///
/// Only folders whose named process is gone
/// Every failure is skipped
fn sweep_dead_runs() {
    // Folders first, so a run started since is in the process list
    let Ok(entries) = std::fs::read_dir(test_dir()) else {
        return;
    };
    let entries: Vec<_> = entries.flatten().collect();
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::All, true);
    for entry in entries {
        let name = entry.file_name();
        let Some(owner) = name.to_str().and_then(folder_owner) else {
            continue;
        };
        if system.process(Pid::from_u32(owner)).is_some() {
            continue;
        }
        let dir = entry.path();
        end_processes(&system, &dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Kill every process whose program lies in dir, wait bounded
///
/// A process that refuses the kill is not waited on
/// One still there past the bound is printed and left
fn end_processes(system: &System, dir: &Path) {
    let killed: Vec<u32> = ours(dir)
        .into_iter()
        .filter(|(pid, _)| {
            system
                .process(Pid::from_u32(*pid))
                .is_some_and(Process::kill)
        })
        .map(|(pid, _)| pid)
        .collect();
    let mut looks = System::new();
    let left = wait_gone(&killed, KILL_BOUND, |pid| gone_now(&mut looks, pid));
    if !left.is_empty() {
        eprintln!("killed test processes still there after {KILL_BOUND:?}: {left:?}");
    }
}

/// Wait until each pid is gone or the bound passes
///
/// Returns the pids still not gone
pub fn wait_gone(pids: &[u32], bound: Duration, mut gone: impl FnMut(u32) -> bool) -> Vec<u32> {
    let deadline = Instant::now() + bound;
    let mut left = pids.to_vec();
    loop {
        left.retain(|&pid| !gone(pid));
        if left.is_empty() || Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(KILL_POLL);
    }
}

/// A process is gone once unlisted or a zombie
///
/// A zombie has exited and only its parent can reap it
pub fn is_gone(status: Option<ProcessStatus>) -> bool {
    matches!(status, None | Some(ProcessStatus::Zombie))
}

/// Whether pid is gone now, read afresh
pub fn gone_now(system: &mut System, pid: u32) -> bool {
    let pid = Pid::from_u32(pid);
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    is_gone(system.process(pid).map(Process::status))
}

/// Process id a test folder name gives, none for other names
fn folder_owner(name: &str) -> Option<u32> {
    name.strip_prefix(FOLDER_PREFIX)?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// Spawn a program the test just copied
///
/// A child forked by another test thread can hold the copy open,
/// so exec fails as text file busy until it execs, then spawn again
pub fn spawn_fresh(command: &mut std::process::Command) -> Child {
    let deadline = Instant::now() + BUSY_BOUND;
    loop {
        match command.spawn() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            spawned => return spawned.unwrap(),
        }
    }
}

/// Running processes whose program is under dir
pub fn ours(dir: &Path) -> Vec<(u32, String)> {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    let prefix = dir.to_string_lossy().to_ascii_lowercase();
    system
        .processes()
        .iter()
        .filter(|(_, process)| {
            process.exe().is_some_and(|exe| {
                exe.to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with(&prefix)
            })
        })
        .map(|(pid, process)| (pid.as_u32(), process.name().to_string_lossy().into_owned()))
        .collect()
}
