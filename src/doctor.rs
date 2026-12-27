//! opi doctor: the whole setup in one check, composed from hub.status, probe.list, hub.doctor and session.list
//!
//! The probe list alone decides the exit: 0 when a probe is available or in use in this hub, 4 when none is.
//! No hub call here changes a probe or a target.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use opi_client::{ClientError, Options};
use opi_protocol::{
    HUB_LOG_FILE, HubStatus, HubStatusResult, Lenient, ProbeConnectionState, ProbeIdentity,
    ProbeList, SessionList, SessionStatus,
};
use serde_json::{Value, json};

use crate::hub::{self, DoctorResult, key_and_log_text};
use crate::life::{self, Connected, Found, HUB_OUTPUT_LOG, Start, StartFlags};
use crate::out::Out;
use crate::output::{Failure, Rendered};
use crate::{Environment, warn_bounds};

/// The command a failed doctor tells the user to run again
const RETRY: &str = "opi doctor";
/// The hub's finding kind when its probes are usable
const OK_KIND: &str = "ok";
/// The hub's finding kind for no probe, printed as the CLI's `no_probe`
const NO_DEVICE_KIND: &str = "no_device";
/// The doctor status, and failure name, for no probe listed
const NO_PROBE: &str = "no_probe";
/// The doctor status when a probe is usable
const READY: &str = "ready";
/// The doctor status, and failure name, for a probe the user may not open
const PERMISSION: &str = "permission";
/// The doctor status, and failure name, for a probe another program holds
const BUSY_DEVICE: &str = "busy_device";
/// The doctor status, and failure name, for a probe that fails for another reason
const DRIVER: &str = "driver";

/// Connect (may start a hub), then compose the check; exit 3 for no hub, 4 for no usable probe
pub async fn run(
    environment: &Environment,
    flag: Option<&str>,
    options: &Options,
    out: &Out,
) -> Result<Rendered, Failure> {
    let start = Start::IfNone(StartFlags::default());
    let connected = match life::connect(environment, flag, options, start).await {
        Ok(connected) => connected,
        Err(failure) => return Err(no_hub(failure, environment, flag)),
    };
    warn_bounds(&connected.client, out).await;
    let outcome = check(&connected).await;
    connected.client.close().await;
    outcome
}

/// A failed connect keeps its exit, name and message; the text adds the fix, the retry and the log
fn no_hub(failure: Failure, environment: &Environment, flag: Option<&str>) -> Failure {
    let mut report = format!("OPI setup: no working opi-hub ({})\n", failure.name());
    // Another Hub API: the error line after it gives the next step
    if failure.name() == "protocol_mismatch" {
        report.push_str("Fix: fix the error below, then retry.\n");
        let _ = writeln!(report, "Retry: {RETRY}");
        return failure.with_report(report);
    }
    // A hub named by URL is never started here, its log is on its own machine; string write cannot fail
    if let Ok(Some(dial)) = life::dial(environment, flag) {
        let _ = writeln!(
            report,
            "Fix: check that the opi-hub at {} runs and answers, then retry.",
            dial.url()
        );
        let _ = writeln!(report, "Retry: {RETRY}");
    } else {
        let log_dir = life::hub_paths(environment).ok().map(|paths| paths.log_dir);
        match &log_dir {
            Some(log_dir) => {
                let _ = writeln!(
                    report,
                    "Fix: open {}; fix the error it reports, then retry.",
                    log_dir.join(HUB_OUTPUT_LOG).display()
                );
            }
            None => report.push_str("Fix: fix the error below, then retry.\n"),
        }
        let _ = writeln!(report, "Retry: {RETRY}");
        if let Some(log_dir) = &log_dir {
            let _ = writeln!(report, "Hub log: {}", log_dir.join(HUB_LOG_FILE).display());
            let _ = writeln!(
                report,
                "Hub output log: {}",
                log_dir.join(HUB_OUTPUT_LOG).display()
            );
        }
    }
    failure.with_report(report)
}

/// How the hub was reached, as the hub line and the document say it
#[derive(Clone, Copy)]
struct Reach {
    started: bool,
    remote: bool,
}

impl Reach {
    fn of(found: &Found) -> Self {
        match found {
            Found::Override(_) => Self {
                started: false,
                remote: true,
            },
            Found::Discovered { started, .. } => Self {
                started: *started,
                remote: false,
            },
        }
    }
}

/// One listed probe with the session that holds it, when one does
struct Probe {
    identity: ProbeIdentity,
    session: Option<String>,
}

impl Probe {
    fn state(&self) -> Option<ProbeConnectionState> {
        match &self.identity.connection_state {
            Lenient::Known(state) => Some(*state),
            Lenient::Unknown(_) => None,
        }
    }

    /// Available, or in use in this hub (held by a session or an attach under way)
    fn usable(&self) -> bool {
        matches!(
            self.state(),
            Some(ProbeConnectionState::Available | ProbeConnectionState::InUse)
        )
    }

    /// The state word as the hub sends it
    fn state_word(&self) -> String {
        match &self.identity.connection_state {
            Lenient::Known(state) => word(state),
            Lenient::Unknown(raw) => raw.clone(),
        }
    }

    fn json(&self) -> Value {
        let attaching = self.state() == Some(ProbeConnectionState::InUse) && self.session.is_none();
        json!({
            "selector": self.identity.selector,
            "kind": word(&self.identity.kind),
            "serial": self.identity.serial,
            "state": self.state_word(),
            "session": self.session,
            "attaching": attaching,
        })
    }

    fn line(&self) -> String {
        let serial = self
            .identity
            .serial
            .as_deref()
            .map(|serial| format!(" [serial {serial}]"))
            .unwrap_or_default();
        let state = match (self.state(), &self.session) {
            (Some(ProbeConnectionState::Available), _) => "ready".to_owned(),
            (Some(ProbeConnectionState::InUse), Some(session)) => {
                format!("in use by session {session}")
            }
            (Some(ProbeConnectionState::InUse), None) => {
                "in use in this hub (attaching)".to_owned()
            }
            (Some(ProbeConnectionState::Busy), _) => "busy in another program".to_owned(),
            (Some(ProbeConnectionState::PermissionDenied), _) => "permission denied".to_owned(),
            (Some(ProbeConnectionState::Error), _) => "error".to_owned(),
            (None, _) => self.state_word(),
        };
        format!("Probe: {}{serial}: {state}\n", self.identity.selector)
    }
}

/// A serde unit enum's word, as the hub sends it
fn word(value: &impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(word)) => word,
        _ => "unknown".to_owned(),
    }
}

/// The composed check on a connected hub
async fn check(connected: &Connected) -> Result<Rendered, Failure> {
    let client = &connected.client;
    let reach = Reach::of(&connected.found);
    let status = client
        .call::<HubStatus>(())
        .await
        .map_err(|error| Failure::client(&error))?;
    // A discovery that fails as a whole is a finding, not a doctor failure
    let (listed, list_error) = match client.call::<ProbeList>(()).await {
        Ok(list) => (list.probes, None),
        Err(error @ ClientError::Hub { .. }) => (Vec::new(), Some(Failure::client(&error))),
        Err(error) => return Err(Failure::client(&error)),
    };
    let doctor = hub::doctor(client, &connected.dial)
        .await
        .map_err(|error| Failure::client(&error))?;
    let sessions = if listed
        .iter()
        .any(|probe| probe.connection_state == Lenient::Known(ProbeConnectionState::InUse))
    {
        client
            .call::<SessionList>(())
            .await
            .map_err(|error| Failure::client(&error))?
            .sessions
    } else {
        Vec::new()
    };
    let probes: Vec<Probe> = listed
        .into_iter()
        .map(|identity| Probe {
            session: holder(&sessions, &identity.selector),
            identity,
        })
        .collect();
    let report = Report {
        reach,
        status,
        probes,
        list_error,
        doctor,
        output_log: None,
    }
    .with_output_log(&connected.found);
    match report.blocked() {
        None => Ok(Rendered {
            json: report.json(READY)?,
            human: report.text(READY, None),
        }),
        Some((name, advice)) => {
            let text = report.text(&name, Some(&advice));
            Err(Failure::setup(&name, advice, report.json(&name)?, text))
        }
    }
}

/// Ids of the sessions on a probe, comma separated; none while an attach is under way
fn holder(sessions: &[SessionStatus], selector: &str) -> Option<String> {
    let ids: Vec<String> = sessions
        .iter()
        .filter(|session| {
            session
                .probe
                .as_ref()
                .is_some_and(|probe| probe.selector == selector)
        })
        .map(|session| session.session_id.to_string())
        .collect();
    (!ids.is_empty()).then(|| ids.join(", "))
}

/// Everything doctor learned, printed as the document and as text
struct Report {
    reach: Reach,
    status: HubStatusResult,
    probes: Vec<Probe>,
    /// probe.list's own failure when discovery failed as a whole
    list_error: Option<Failure>,
    doctor: DoctorResult,
    /// hub-output.log of a hub this command started, when it exists
    output_log: Option<PathBuf>,
}

impl Report {
    fn with_output_log(mut self, found: &Found) -> Self {
        if self.reach.started
            && let Found::Discovered { .. } = found
        {
            let path = Path::new(&self.status.log_dir).join(HUB_OUTPUT_LOG);
            self.output_log = path.is_file().then_some(path);
        }
        self
    }

    /// The hub's first finding, when it sent one
    fn finding(&self) -> Option<&hub::Finding> {
        self.doctor.findings.first()
    }

    /// None when a probe is usable, else the failure name and the fix
    fn blocked(&self) -> Option<(String, String)> {
        if self.probes.iter().any(Probe::usable) {
            return None;
        }
        // The hub's finding says why, unless its own discovery saw a usable probe (two discoveries raced)
        if let Some(finding) = self.finding().filter(|finding| finding.kind != OK_KIND) {
            let name = if finding.kind == NO_DEVICE_KIND {
                NO_PROBE
            } else {
                finding.kind.as_str()
            };
            return Some((name.to_owned(), finding.message.clone()));
        }
        let Some(first) = self.probes.first() else {
            return Some((
                NO_PROBE.to_owned(),
                "No debug probe is connected.".to_owned(),
            ));
        };
        let name = match first.state() {
            Some(ProbeConnectionState::PermissionDenied) => PERMISSION,
            Some(ProbeConnectionState::Busy) => BUSY_DEVICE,
            _ => DRIVER,
        };
        let advice = format!(
            "probe {} is {}: reconnect it, then run {RETRY} again.",
            first.identity.selector,
            first.state_word()
        );
        Some((name.to_owned(), advice))
    }

    /// The hub's own log, on the hub's machine for a hub reached by URL
    fn hub_log(&self) -> PathBuf {
        Path::new(&self.status.log_dir).join(HUB_LOG_FILE)
    }

    /// One attach command per free probe, each runs as written
    /// Attach looks at every listed probe, so a list of more than one needs --probe
    fn attach_commands(&self) -> impl Iterator<Item = String> + '_ {
        self.probes
            .iter()
            .filter(|probe| probe.state() == Some(ProbeConnectionState::Available))
            .map(|free| {
                if self.probes.len() > 1 {
                    format!("opi session attach --probe {}", free.identity.selector)
                } else {
                    "opi session attach".to_owned()
                }
            })
    }

    /// The next command; none when no probe is free
    fn next(&self) -> Option<String> {
        self.attach_commands().next()
    }

    fn json(&self, status: &str) -> Result<Value, Failure> {
        // findings, hub_key and action_log keep the names and shapes of the old opi hub doctor
        let mut document = Failure::encode(&self.doctor)?;
        document["status"] = json!(status);
        document["hub"] = json!({
            "version": self.status.hub_version,
            "api_version": self.status.api_version,
            "endpoint": self.status.endpoint,
            "started": self.reach.started,
            "remote": self.reach.remote,
        });
        document["probes"] = self.probes.iter().map(Probe::json).collect();
        if let Some(error) = &self.list_error {
            document["probe_list_error"] = json!({"name": error.name(), "message": error.message});
        }
        document["hub_log"] = json!({
            "path": self.hub_log().display().to_string(),
            "output_log": self.output_log.as_ref().map(|path| path.display().to_string()),
            "on_hub_machine": self.reach.remote,
        });
        document["next"] = json!(if status == READY { self.next() } else { None });
        Ok(document)
    }

    /// Status, hub, probes, then the fix and retry or the next command, the log and today's key lines
    fn text(&self, status: &str, fix: Option<&str>) -> String {
        let mut text = String::new();
        // String write cannot fail
        let _ = writeln!(text, "OPI setup: {}", status_text(status));
        let how = match (self.reach.remote, self.reach.started) {
            (true, _) => "reached by URL",
            (false, true) => "started by this command",
            (false, false) => "already running",
        };
        let _ = writeln!(
            text,
            "Hub: {} (API {}) at {}, {how}",
            self.status.hub_version, self.status.api_version, self.status.endpoint
        );
        for probe in &self.probes {
            text.push_str(&probe.line());
        }
        if let Some(error) = &self.list_error {
            let _ = writeln!(text, "Probe list: {}: {}", error.name(), error.message);
        }
        match fix {
            Some(fix) => {
                let _ = writeln!(text, "Fix: {fix}");
                let _ = writeln!(text, "Retry: {RETRY}");
            }
            // Faults on other probes stay visible when one is usable
            None => {
                for finding in self.doctor.findings.iter().filter(|f| f.kind != OK_KIND) {
                    let _ = writeln!(text, "Finding: {}: {}", finding.kind, finding.message);
                }
            }
        }
        let remote = if self.reach.remote {
            " (on the hub's machine)"
        } else {
            ""
        };
        let _ = writeln!(text, "Hub log: {}{remote}", self.hub_log().display());
        if let Some(path) = &self.output_log {
            let _ = writeln!(text, "Hub output log: {}", path.display());
        }
        if fix.is_none()
            && let Some(next) = self.next()
        {
            let _ = writeln!(text, "Next: {next}");
            for other in self.attach_commands().skip(1) {
                let _ = writeln!(text, "  or: {other}");
            }
            let _ = writeln!(
                text,
                "Or name the chip: `opi target search <part>` finds its name, then add --target NAME. \
                 Some chips need it"
            );
        }
        text.push_str(&key_and_log_text(&self.doctor));
        text
    }
}

/// The status line's words for a doctor status
fn status_text(status: &str) -> &str {
    match status {
        READY => "ready",
        NO_PROBE => "no probe found",
        PERMISSION => "USB access blocked",
        BUSY_DEVICE => "probe busy",
        DRIVER => "probe driver fault",
        other => other,
    }
}
