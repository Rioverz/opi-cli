//! opi-hub commands start, status and stop, and the hub.doctor call opi doctor makes

use std::fmt::Write;
use std::path::Path;

use opi_client::{Client, ClientError, Options, TrustSource};
use opi_crash::private::{FolderKind, PrivateFolder};
use opi_identity::{Fingerprint, HubFolders, IdentityError, RotateError, pin_of_pem};
use opi_protocol::{
    ACCESS_KEY_FILE, AccessKeyRecord, Call, CutFlash, ForceRefusal, HubStatus, HubStatusResult,
    HubStop, HubStopParams, Method, SessionList, SessionStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::Environment;
use crate::confirm::Confirm;
use crate::exit_codes::Exit;
use crate::feed;
use crate::life::{self, Connected, Dial, Found, StartFlags, UNATTENDED_TAKEOVER_FLAG};
use crate::output::{Failure, OwnName, Rendered};

pub async fn start(connected: &Connected, flags: StartFlags) -> Result<Rendered, Failure> {
    let status = connected
        .client
        .call::<HubStatus>(())
        .await
        .map_err(|error| Failure::client(&error))?;
    let started = matches!(connected.found, Found::Discovered { started: true, .. });
    // Each passed flag with what it does
    let passed: Vec<(&str, &str)> = [
        (
            flags.log_values,
            "--log-values",
            "session files save memory and register values",
        ),
        (
            flags.allow_unattended_takeover,
            UNATTENDED_TAKEOVER_FLAG,
            "any client may take a session with no person asking",
        ),
    ]
    .into_iter()
    .filter(|(given, _, _)| *given)
    .map(|(_, flag, effect)| (flag, effect))
    .collect();
    let first = if started {
        let effects: Vec<&str> = passed.iter().map(|(_, effect)| *effect).collect();
        if effects.is_empty() {
            "started opi-hub\n".to_owned()
        } else {
            format!("started opi-hub ({})\n", effects.join("; "))
        }
    } else {
        let mut text = "opi-hub was already running\n".to_owned();
        for (flag, _) in &passed {
            let _ = writeln!(
                text,
                "{flag} had no effect: opi-hub was already running \
                 (stop it, then start it with {flag})"
            );
        }
        text
    };
    // Members flat as opi hub status prints them, plus started member
    let mut json = Failure::encode(&status)?;
    json["started"] = json!(started);
    if flags.log_values {
        json["log_values_passed"] = json!(started);
    }
    if flags.allow_unattended_takeover {
        json["allow_unattended_takeover_passed"] = json!(started);
    }
    Ok(Rendered {
        json,
        human: format!("{first}{}", human(&status)),
    })
}

/// Stop opi-hub via the hub.stop call
///
/// Asks first when sessions are open, closes them and cuts off GDB
/// Force also cuts a started flash, its target state then uncertain
pub async fn stop(
    connected: &Connected,
    confirm: Confirm,
    force: bool,
) -> Result<Rendered, Failure> {
    let client = &connected.client;
    let sessions = client
        .call::<SessionList>(())
        .await
        .map_err(|error| Failure::client(&error))?
        .sessions;
    if !sessions.is_empty() {
        let mut listed = open_sessions(&sessions);
        if force {
            listed
                .push_str("\nA flash already started is cut; its target state is then uncertain.");
        }
        confirm
            .ask(&listed, "Stop opi-hub and close them? [y/N] ")
            .await?;
    }
    let params = HubStopParams {
        force,
        operator_token: connected.operator_token.clone().filter(|_| force),
    };
    let result = client
        .call::<HubStop>(params)
        .await
        .map_err(|error| refused_force(&error))?;
    if let Found::Discovered { record, paths, .. } = &connected.found {
        life::wait_gone(paths, record).await?;
    }
    let endpoint = connected.found.endpoint();
    let mut json = json!({"endpoint": endpoint, "sessions_closed": result.sessions});
    let mut human = format!(
        "stopped opi-hub at {endpoint} ({} session(s) closed)\n",
        result.sessions
    );
    if force {
        json["forced"] = json!(true);
    }
    if let Some(cutting) = &result.cutting {
        json["cutting"] = Failure::encode(cutting)?;
        human.push_str(&cut_flashes(cutting));
    }
    Ok(Rendered { json, human })
}

/// Flashes a forced stop aborts unless they end first, one per line
fn cut_flashes(cutting: &[CutFlash]) -> String {
    let mut text = String::new();
    for flash in cutting {
        let progress = flash.last_progress.as_ref().map_or_else(
            || "no progress reported".to_owned(),
            |last| {
                format!(
                    "last progress {} {}/{} bytes",
                    last.stage.as_str(),
                    last.bytes_done,
                    last.total_bytes
                )
            },
        );
        // String write cannot fail
        let _ = writeln!(
            text,
            "cut flash: session {}: {} on {}, {progress}; target state uncertain",
            flash.session_id,
            flash.target.as_deref().unwrap_or("-"),
            flash.probe.selector,
        );
    }
    text
}

/// Stop failure, a forced call refused as not holder says why
fn refused_force(error: &ClientError) -> Failure {
    let mut failure = Failure::client(error);
    let ClientError::Hub {
        data: Some(data), ..
    } = error
    else {
        return failure;
    };
    let refused = data
        .other
        .get("force_refused")
        .and_then(|value| serde_json::from_value::<ForceRefusal>(value.clone()).ok());
    if refused != Some(ForceRefusal::NotHolder) {
        return failure;
    }
    let not_held: Vec<&str> = data
        .other
        .get("not_held")
        .and_then(Value::as_array)
        .map(|sessions| sessions.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    // String write cannot fail
    let _ = write!(
        failure.message,
        "; the forced stop was refused: this client does not hold session(s) {} and sent no \
         operator token",
        not_held.join(", ")
    );
    failure
}

/// Open sessions, id, target, probe and controller per line
fn open_sessions(sessions: &[SessionStatus]) -> String {
    let mut text = format!(
        "{} session(s) are open; stopping opi-hub closes them:",
        sessions.len()
    );
    for session in sessions {
        let target = session
            .target
            .as_ref()
            .map_or("-", |target| target.probe_rs_target.as_str());
        let probe = session
            .probe
            .as_ref()
            .map_or("-", |probe| probe.selector.as_str());
        let controller = session.controller.as_ref().map_or_else(
            || "no controller".to_owned(),
            |owner| {
                format!(
                    "controlled by {}",
                    owner.client_id.as_deref().unwrap_or("an unnamed client")
                )
            },
        );
        // String write cannot fail
        let _ = write!(
            text,
            "\n  session {}: {target} on {probe}, {controller}",
            session.session_id
        );
    }
    text
}

pub async fn status(client: &Client) -> Result<Rendered, Failure> {
    let status = client
        .call::<HubStatus>(())
        .await
        .map_err(|error| Failure::client(&error))?;
    Ok(Rendered {
        json: Failure::encode(&status)?,
        human: human(&status),
    })
}

fn human(status: &HubStatusResult) -> String {
    let mut text = String::new();
    // String write cannot fail
    let _ = writeln!(
        text,
        "opi-hub {} (API {}) at {}",
        status.hub_version, status.api_version, status.endpoint
    );
    let _ = writeln!(
        text,
        "  pid {}, up {}.{} s",
        status.pid,
        status.uptime_ms / 1000,
        status.uptime_ms % 1000 / 100
    );
    let _ = writeln!(text, "  log dir: {}", status.log_dir);
    let _ = writeln!(text, "  discovery file: {}", status.discovery_path);
    text
}

/// Local call type, none in opi-protocol
///
/// Takes no params, opi-hub refuses any
#[derive(Debug, Clone, Copy)]
pub struct HubDoctor;

impl Call for HubDoctor {
    const METHOD: Method = Method::HubDoctor;
    type Params = ();
    type Result = DoctorResult;
}

/// Doctor result, unknown members kept for JSON output
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorResult {
    pub findings: Vec<Finding>,
    /// Key the dial checked the hub against, set by opi-cli not the hub
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_key: Option<HubKey>,
    /// Why the run folder key did not read again after the dial
    #[serde(skip)]
    pub key_problem: Option<String>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// Key file of a dial, its fingerprint only for the run folder key
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubKey {
    pub fingerprint: Option<String>,
    pub key_file: String,
}

impl HubKey {
    /// Key of a dial, with why its fingerprint is not readable
    fn of(dial: &Dial) -> (HubKey, Option<String>) {
        match dial {
            Dial::KeyFile { key_file, .. } => (
                HubKey {
                    fingerprint: None,
                    key_file: key_file.display().to_string(),
                },
                None,
            ),
            Dial::RunFolder { run_dir, .. } => {
                let key_file = run_dir.join(ACCESS_KEY_FILE).display().to_string();
                match run_folder_key(run_dir) {
                    Ok(fingerprint) => (
                        HubKey {
                            fingerprint: Some(fingerprint_text(fingerprint)),
                            key_file,
                        },
                        None,
                    ),
                    Err(reason) => (
                        HubKey {
                            fingerprint: None,
                            key_file,
                        },
                        Some(reason),
                    ),
                }
            }
        }
    }
}

/// Fingerprint of access.key certificate, read as the dial reads it
fn run_folder_key(run_dir: &Path) -> Result<Fingerprint, String> {
    let folder = PrivateFolder::check_read_only(run_dir, FolderKind::Run)
        .map_err(|refusal| refusal.to_string())?;
    let bytes = folder
        .read_existing(ACCESS_KEY_FILE)
        .map_err(|refusal| refusal.to_string())?;
    let record: AccessKeyRecord = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{ACCESS_KEY_FILE} does not read: {error}"))?;
    pin_of_pem(record.cert.as_bytes())
        .ok_or_else(|| format!("the certificate in {ACCESS_KEY_FILE} does not read"))
}

/// Action log member of a doctor result, as the hub sends it
#[derive(Deserialize)]
struct ActionLog {
    path: String,
    unwritten: u64,
    first_unwritten_at_ms: Option<u64>,
}

/// Doctor finding with kind kept as opi-hub text
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub kind: String,
    pub message: String,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// hub.doctor's findings with the key the dial proved
pub async fn doctor(client: &Client, dial: &Dial) -> Result<DoctorResult, ClientError> {
    let mut result = client.call::<HubDoctor>(()).await?;
    let (hub_key, key_problem) = HubKey::of(dial);
    result.hub_key = Some(hub_key);
    result.key_problem = key_problem;
    Ok(result)
}

/// One line per finding, then the key lines and the action log line
#[cfg(test)]
pub fn doctor_text(result: &DoctorResult) -> String {
    let mut text = String::new();
    if result.findings.is_empty() {
        text.push_str("no findings\n");
    }
    // String write cannot fail
    for finding in &result.findings {
        let _ = writeln!(text, "{}: {}", finding.kind, finding.message);
    }
    text.push_str(&key_and_log_text(result));
    text
}

/// The hub key lines and the action log line of a doctor result
pub fn key_and_log_text(result: &DoctorResult) -> String {
    let mut text = String::new();
    // String write cannot fail
    if let Some(key) = &result.hub_key {
        if let Some(fingerprint) = &key.fingerprint {
            let _ = writeln!(text, "hub key: {fingerprint}");
        } else if let Some(reason) = &result.key_problem {
            let _ = writeln!(text, "hub key: not readable: {reason}");
        }
        let _ = writeln!(text, "hub key file: {}", key.key_file);
    }
    // A member that does not read prints no line, JSON keeps it
    let log = result
        .other
        .get("action_log")
        .and_then(|member| ActionLog::deserialize(member).ok());
    if let Some(log) = log {
        if log.unwritten == 0 {
            let _ = writeln!(text, "action log: {}", log.path);
        } else {
            let _ = writeln!(
                text,
                "action log: {} ({} lines not written since start, first at {} UTC)",
                log.path,
                log.unwritten,
                feed::clock(log.first_unwritten_at_ms)
            );
        }
    }
    text
}

/// Fingerprint as opi-cli prints it, 64 lowercase hexadecimal digits
pub fn fingerprint_text(fingerprint: Fingerprint) -> String {
    fingerprint.to_string().replace(':', "")
}

/// Prove the hub of a named key file holds a key, then save it
///
/// Pin store is in the account state folder, whatever the data root
pub async fn trust(
    environment: &Environment,
    flag: Option<&str>,
    source: TrustSource,
    options: &Options,
) -> Result<Rendered, Failure> {
    let Some(Dial::KeyFile {
        url,
        key_file,
        pin_store,
    }) = life::dial(environment, flag)?
    else {
        return Err(Failure::usage(
            "opi hub trust needs OPI_HUB_KEY_FILE and --hub or OPI_HUB_URL",
        ));
    };
    let saved = Box::pin(opi_client::trust_key_file(
        &url,
        &key_file,
        &source,
        &pin_store,
        options.clone(),
    ))
    .await
    .map_err(|error| Failure::connect(&url, &error))?;
    let fingerprint = fingerprint_text(saved);
    let key_file = key_file.display().to_string();
    Ok(Rendered {
        human: format!("saved opi-hub key {fingerprint} for {key_file}\n"),
        json: json!({"key_file": key_file, "fingerprint": fingerprint}),
    })
}

/// New hub key in the folders the hub uses, refused while it runs
pub fn rotate(environment: &Environment) -> Result<Rendered, Failure> {
    let run_dir = life::hub_paths(environment)?.run_dir;
    let state_dir = life::state_dir(environment)?;
    let folders = HubFolders::check(&run_dir, &state_dir)
        .map_err(|refusal| Failure::own(Exit::Hub, OwnName::HubAccess, refusal.to_string()))?;
    let fingerprint = match opi_identity::rotate(&folders.state, &folders.run) {
        Ok(fingerprint) => fingerprint_text(fingerprint),
        Err(error @ RotateError::HubRunning) => {
            return Err(Failure::hub_running(error.to_string()));
        }
        // Key generation failing is not a folder fault
        Err(error @ RotateError::Identity(IdentityError::Make(_))) => {
            return Err(Failure::internal(format!(
                "cannot rotate the opi-hub key: {error}"
            )));
        }
        Err(error) => {
            return Err(Failure::own(
                Exit::Hub,
                OwnName::HubAccess,
                format!("cannot rotate the opi-hub key: {error}"),
            ));
        }
    };
    Ok(Rendered {
        human: format!(
            "new opi-hub key {fingerprint}; clients that saved the old key must trust the new one\n"
        ),
        json: json!({"fingerprint": fingerprint}),
    })
}
