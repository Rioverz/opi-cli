//! `opi update`, a newer release found and installed by its own script

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::Environment;
use crate::confirm::Decision;
use crate::exit_codes::Exit;
use crate::life::var;
use crate::out::{Batch, Out};
use crate::output::{Failure, OwnName, Rendered};

/// Release pages of OPI
const RELEASES: &str = "https://github.com/Rioverz/opi/releases";
/// Other release root, for tests and development
const ROOT_VARIABLE: &str = "OPI_UPDATE_URL";

/// Version of this opi
const OWN: &str = env!("CARGO_PKG_VERSION");

/// Names the release version on every platform
const LINUX_SCRIPT: &str = "install.sh";
const WINDOWS_SCRIPT: &str = "install.ps1";
const SUMS: &str = "sha256.sum";

/// Exit code of an install script that refused and changed nothing
const REFUSED: i32 = 10;

/// Limit of one request for a small file, with wget of each wait in it
///
/// Measured 0.7 s at most from GitHub, the rest is for slow networks
const REQUEST_LIMIT: Duration = Duration::from_secs(30);

/// Release version, only three numbers, so no other text gets into a URL
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version([u64; 3]);

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.');
        let mut number = || {
            let part = parts.next()?;
            // A u64 parse alone takes a plus sign
            part.bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| part.parse().ok())?
        };
        let version = Self([number()?, number()?, number()?]);
        parts.next().is_none().then_some(version)
    }

    /// Whether this release is newer than this opi
    ///
    /// A pre-release is older than its release
    fn is_newer(self) -> bool {
        let own = Self::parse(OWN.split(['-', '+']).next().unwrap_or(OWN));
        (Some(self), true) > (own, !OWN.contains('-'))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self([major, minor, patch]) = self;
        write!(f, "{major}.{minor}.{patch}")
    }
}

/// Run `opi update`, with `check` only tell
pub(crate) async fn run(
    check: bool,
    yes: bool,
    environment: &Environment,
    out: &Out,
) -> Result<Rendered, Failure> {
    let root = var(&environment.vars, ROOT_VARIABLE)
        .and_then(|root| root.to_str())
        .map(|root| root.trim_end_matches('/'))
        .filter(|root| !root.is_empty())
        .unwrap_or(RELEASES);
    let (latest, linux_script) = newest(root, environment)?;
    let page = format!("{root}/tag/v{latest}");
    let rendered = |installed: &str, update_available: bool, human: String| Rendered {
        json: json!({
            "installed": installed,
            "latest": latest.to_string(),
            "update_available": update_available,
            "release_url": page,
        }),
        human,
    };
    if !latest.is_newer() {
        let human = format!("OPI {latest} is the newest release.\n");
        return Ok(rendered(OWN, false, human));
    }
    let mut what = format!(
        "OPI update available: {OWN} -> {latest}. Release notes and the archive link: {page}."
    );
    if check {
        let human = format!("{what} Nothing was installed.\n");
        return Ok(rendered(OWN, true, human));
    }
    let confirm = crate::confirm(yes, environment);
    if confirm.decision() != Decision::Refuse {
        what.push_str(
            "\nA running opi-hub is stopped first, with its open sessions, and every running opi-mcp of this install is \
             ended. A flash that is writing, or does not answer in time, stops the update. With \
             OPI_INSTALL_SKIP_HUB_STOP=1 the hub is not asked or stopped.",
        );
    }
    if confirm.decision() == Decision::Go {
        let mut batch = Batch::default();
        batch.err(format!("{what}\n"));
        out.send(batch).await;
        // The script writes to stderr itself
        out.drained().await;
    }
    confirm
        .ask(&what, &format!("Install OPI {latest} now? [y/N] "))
        .await?;
    let base = format!("{root}/download/v{latest}");
    let sums = fetch(&format!("{base}/{SUMS}"), environment)?;
    let (name, script) = if cfg!(windows) {
        let script = fetch(&format!("{base}/{WINDOWS_SCRIPT}"), environment)?;
        (WINDOWS_SCRIPT, script)
    } else {
        (LINUX_SCRIPT, linux_script)
    };
    check_hash(name, &script, &sums, &base)?;
    run_script(name, &script, &base, latest, environment)?;
    let human = format!("OPI {latest} is installed.\n");
    Ok(rendered(&latest.to_string(), false, human))
}

fn failed(message: String) -> Failure {
    Failure::own(Exit::State, OwnName::UpdateFailed, message)
}

fn unreachable(url: &str, reason: &str) -> Failure {
    Failure::own(
        Exit::Hub,
        OwnName::ReleaseUnreachable,
        format!("{url} could not be used: {reason}; nothing was installed"),
    )
}

/// Newest release and its install.sh, whose version line names it
fn newest(root: &str, environment: &Environment) -> Result<(Version, Vec<u8>), Failure> {
    let url = format!("{root}/latest/download/{LINUX_SCRIPT}");
    let script = fetch(&url, environment)?;
    let version = String::from_utf8_lossy(&script)
        .lines()
        .find_map(|line| line.strip_prefix("OPI_VERSION="))
        .and_then(Version::parse)
        .ok_or_else(|| unreachable(&url, "it names no release"))?;
    Ok((version, script))
}

/// One small file by curl, else wget, without the user settings for them
///
/// They can add headers, cookies and names to the request
fn fetch(url: &str, environment: &Environment) -> Result<Vec<u8>, Failure> {
    let limit = REQUEST_LIMIT.as_secs().to_string();
    // Windows ships its own curl, taken by full path
    let curl = if cfg!(windows) {
        system_folder(environment).join("curl.exe")
    } else {
        PathBuf::from("curl")
    };
    // curl takes -q as the first argument only
    let answered = Command::new(curl)
        .args(["-q", "-fsSL", "-A", "opi", "--max-time", &limit, url])
        .stdin(Stdio::null())
        .output();
    let answered = match answered {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Command::new("wget")
            .args(["--no-config", "--no-netrc", "--no-hsts", "--no-cookies"])
            .args(["-U", "opi"])
            .args(["--tries=1", "--timeout", &limit, "-nv", "-O", "-", url])
            .stdin(Stdio::null())
            .output(),
        answered => answered,
    };
    match answered {
        Ok(output) if output.status.success() => Ok(output.stdout),
        Ok(output) => Err(unreachable(url, &reason(&output))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(unreachable(url, "opi needs curl or wget to read it"))
        }
        Err(error) => Err(unreachable(
            url,
            &format!("the download program did not start ({error})"),
        )),
    }
}

/// Windows system folder
fn system_folder(environment: &Environment) -> PathBuf {
    var(&environment.vars, "SystemRoot")
        .map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from)
        .join("System32")
}

/// Last line that is not blank, trimmed
fn last_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(str::to_owned)
}

/// Last line a download program wrote, else how it ended
fn reason(output: &Output) -> String {
    last_line(&output.stderr).unwrap_or_else(|| output.status.to_string())
}

/// Hold a script to its line in the checksum list of the release
///
/// Finds a damaged or wrong file, not a release changed at its source
fn check_hash(name: &str, bytes: &[u8], sums: &[u8], base: &str) -> Result<(), Failure> {
    let mismatch = |reason: &str| {
        Failure::own(
            Exit::Hub,
            OwnName::ReleaseMismatch,
            format!("{base}/{name} {reason}; nothing was installed"),
        )
    };
    let sums = String::from_utf8_lossy(sums);
    let want = sums
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(_, file)| file.trim_start_matches([' ', '*']) == name)
        .map(|(sum, _)| sum)
        .ok_or_else(|| mismatch(&format!("has no line in the release's {SUMS}")))?;
    if want.eq_ignore_ascii_case(&format!("{:x}", Sha256::digest(bytes))) {
        Ok(())
    } else {
        Err(mismatch(&format!("does not match its SHA-256 in {SUMS}")))
    }
}

/// Run the checked script with no input, its stderr passed through
///
/// Its stdout holds only the line that says why it refused
fn run_script(
    name: &str,
    script: &[u8],
    base: &str,
    version: Version,
    environment: &Environment,
) -> Result<(), Failure> {
    let not_started = |error: io::Error| {
        failed(format!(
            "the install script could not be started ({error}); nothing was changed"
        ))
    };
    let folder = tempfile::Builder::new()
        .prefix("opi-update-")
        .tempdir()
        .map_err(not_started)?;
    let path = folder.path().join(name);
    std::fs::write(&path, script).map_err(not_started)?;
    let mut command = if cfg!(windows) {
        let shell = system_folder(environment).join("WindowsPowerShell\\v1.0\\powershell.exe");
        let mut command = Command::new(shell);
        command
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            // Module folders of PowerShell 7 break Windows PowerShell
            .env_remove("PSModulePath");
        command
    } else {
        Command::new("sh")
    };
    let own = environment
        .exe_dir
        .as_ref()
        .ok_or_else(|| failed("opi could not read its own path; nothing was changed".to_owned()))?
        .join(format!("opi{}", std::env::consts::EXE_SUFFIX));
    let output = command
        .arg(&path)
        .env("OPI_INSTALL_BASE_URL", base)
        .env("OPI_UPDATE_FROM", own)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(not_started)?;
    if output.status.success() {
        return Ok(());
    }
    if output.status.code() == Some(REFUSED)
        && let Some(line) = last_line(&output.stdout)
    {
        return Err(Failure::own(Exit::State, OwnName::UpdateRefused, line));
    }
    Err(failed(format!(
        "the install script of OPI {version} ended with an error ({}); its output says why",
        output.status
    )))
}
