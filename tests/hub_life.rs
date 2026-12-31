//! opi-hub start and stop with real processes, own dir per test

mod common;

use std::fmt::Write;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

use common::hub::{code, dead_wss_url, run_folder_key, wss_url};
use common::install::{Hub, Install, ours, spawn_fresh};
use common::{CLOSED_URL, Running, document, error_name, example, hub_log_dir, run, system_path};
use opi_cli::life::{HUB_LOCK_FILE, HUB_OUTPUT_LOG, HUB_START_TIMEOUT, START_LOCK_FILE};
use opi_protocol::{
    ACCESS_KEY_FILE, CONNECT_BOUND, DISCOVERY_FILE, HUB_LOG_FILE, Lenient, Method, Notification,
    OperationPhase, SessionOperationParams, TIMING_ENV, WorkerCommand,
};
use serde_json::Value;

const EXE: &str = std::env::consts::EXE_SUFFIX;
/// opi-hub process end wait
const END_BOUND: Duration = Duration::from_secs(15);
/// opi-cli reaches start lock wait after spawn and one discovery
const LOCK_SETTLE: Duration = Duration::from_secs(1);
/// opi-hub log line wait after opi-cli returns, measured under 1 ms
const LOG_BOUND: Duration = Duration::from_secs(5);
/// opi-hub log line when it saves values
const SAVES_VALUES: &str = "opi-hub: warning: --log-values:";
/// opi-hub log line when it leaves values out
const LEAVES_VALUES_OUT: &str = "opi-hub: session files leave out memory and register values";
/// opi-cli line when the hub was already running
const NO_EFFECT: &str = "--log-values had no effect: opi-hub was already running (stop it, then start it with --log-values)";
/// opi-hub log line when its operator allowed unattended takeover
const ALLOWS_UNATTENDED: &str = "opi-hub: warning: --allow-unattended-takeover:";
/// opi-hub log line when unattended takeover is refused
const REFUSES_UNATTENDED: &str = "opi-hub: unattended takeover refused";
/// opi-cli question line when a forced stop cuts a flash
const FLASH_CUT: &str = "Its sessions end, and a flash it runs is cut; the next opi-hub reports \
     that probe and target flash-uncertain.";
/// opi-cli line when the hub was already running, takeover flag given
const NO_EFFECT_UNATTENDED: &str = "--allow-unattended-takeover had no effect: opi-hub was already running (stop it, then start it with --allow-unattended-takeover)";
/// Connections the hang mode fake hub has accepted, in data dir
const HUNG_ACCEPTED_FILE: &str = "fake-hub.accepted";
/// Time for both watches to subscribe before the stop
const HELD_SETTLE: Duration = Duration::from_secs(2);
/// Wait for a watch to subscribe, then for the read it shows
const ISSUE_BOUND: Duration = Duration::from_secs(10);
/// opi-hub timing line of one worker exchange
const EXCHANGE_LINE: &str = "TIMING hub-worker ";
/// Process start, connect and the CLI poll past the stop wait
const STOP_SLACK: Duration = Duration::from_secs(10);
/// First opi-cli check plus at most one stale check by the new hub
const MOST_HUNG_CONNECTS: u32 = 2;
/// Pause between looks of the auto-start step clock
const STEP_LOOK: Duration = Duration::from_millis(100);

/// Each auto-start step first seen, time from opi-cli start, by files
#[derive(Default)]
struct Steps {
    lock_wait: Option<Duration>,
    hub_spawned: Option<Duration>,
    new_record: Option<Duration>,
    opi_exit: Option<Duration>,
}

impl std::fmt::Display for Steps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seen = |moment: Option<Duration>| {
            moment.map_or_else(|| "not seen".to_owned(), |at| format!("{at:?}"))
        };
        write!(
            f,
            "start lock wait {}, Hub spawned {}, new record {}, opi-cli exit {}",
            seen(self.lock_wait),
            seen(self.hub_spawned),
            seen(self.new_record),
            seen(self.opi_exit)
        )
    }
}

impl Install {
    fn record(&self) -> Option<Value> {
        let text = std::fs::read(self.data.join(DISCOVERY_FILE)).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// Arguments file beside the installed scripted worker, one per line
    fn worker_args(&self, args: &[&str]) {
        std::fs::write(
            self.dir.path().join("opi-scripted-worker.args"),
            args.join("\n") + "\n",
        )
        .unwrap();
    }

    /// Start installed opi-cli, output piped, for a command that blocks
    fn spawn_opi(&self, args: &[&str]) -> Child {
        spawn_fresh(&mut common::command(&self.program("opi"), args, &self.vars))
    }

    /// Run installed opi-cli, timing auto-start steps by file looks
    ///
    /// File reads only, each moment known to one look
    fn opi_with_steps(&self, args: &[&str], hung: u32) -> (Output, Duration, Steps) {
        let start_lock = self.data.join(START_LOCK_FILE);
        let output_log = self.log_dir().join(HUB_OUTPUT_LOG);
        assert!(
            !start_lock.exists() && !output_log.exists(),
            "{}",
            self.logs()
        );
        let mut steps = Steps::default();
        let started = Instant::now();
        let look = |steps: &mut Steps| {
            let at = started.elapsed();
            if start_lock.exists() {
                steps.lock_wait.get_or_insert(at);
            }
            if output_log.exists() {
                steps.hub_spawned.get_or_insert(at);
            }
            let pid = self.record().and_then(|record| record["pid"].as_u64());
            if pid.is_some_and(|pid| pid != u64::from(hung)) {
                steps.new_record.get_or_insert(at);
            }
        };
        let (output, total) = std::thread::scope(|scope| {
            let run = scope.spawn(|| (self.opi(args), started.elapsed()));
            while !run.is_finished() {
                look(&mut steps);
                std::thread::sleep(STEP_LOOK);
            }
            run.join().unwrap()
        });
        // Catch steps from the last sleep
        look(&mut steps);
        steps.opi_exit = Some(total);
        (output, total, steps)
    }

    /// Fake hub hub.stop params, one JSON text per call
    fn shutdown_params(&self) -> Vec<String> {
        std::fs::read_to_string(self.data.join("fake-hub.shutdown"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn wait_for_record(&self) -> Value {
        let deadline = Instant::now() + END_BOUND;
        loop {
            if let Some(record) = self.record() {
                return record;
            }
            assert!(Instant::now() < deadline, "no discovery record");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Running processes from this dir except opi-cli
    fn processes(&self) -> Vec<(u32, String)> {
        let opi = format!("opi{EXE}").to_ascii_lowercase();
        let mut found: Vec<(u32, String)> = ours(self.dir.path())
            .into_iter()
            .filter(|(_, name)| name.to_ascii_lowercase() != opi)
            .collect();
        found.sort();
        found
    }

    /// Running hub pids from this dir
    fn hubs(&self) -> Vec<u32> {
        let hub = format!("opi-hub{EXE}").to_ascii_lowercase();
        self.processes()
            .into_iter()
            .filter(|(_, name)| name.to_ascii_lowercase() == hub)
            .map(|(pid, _)| pid)
            .collect()
    }

    /// Wait for opi-hub pids check, false at end bound
    fn wait_for_hubs(&self, check: impl Fn(&[u32]) -> bool) -> bool {
        let deadline = Instant::now() + END_BOUND;
        while Instant::now() < deadline {
            if check(&self.hubs()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// opi-hub log folder of this install
    fn log_dir(&self) -> PathBuf {
        hub_log_dir(&self.data)
    }

    /// opi-hub log file of this install
    fn hub_log(&self) -> PathBuf {
        self.log_dir().join(HUB_LOG_FILE)
    }

    /// Wait for opi-hub log text that passes check, false at log bound
    fn wait_for_log_text(&self, check: impl Fn(&str) -> bool) -> bool {
        let deadline = Instant::now() + LOG_BOUND;
        while Instant::now() < deadline {
            if std::fs::read_to_string(self.hub_log()).is_ok_and(|text| check(&text)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Wait for line in opi-hub log, false at log bound
    fn wait_for_log(&self, line: &str) -> bool {
        self.wait_for_log_text(|text| text.contains(line))
    }

    /// opi-hub log exchange lines, each from its timing tag on
    fn exchange_lines(&self) -> Vec<String> {
        exchanges(&std::fs::read_to_string(self.hub_log()).unwrap_or_default())
    }

    /// Wait for an exchange line of command with outcome
    fn wait_for_exchange(&self, command: &str, outcome: &str) -> bool {
        self.wait_for_log_text(|text| {
            exchanges(text)
                .iter()
                .any(|line| is_exchange(line, command, outcome))
        })
    }

    /// Start a JSON watch, back once it has subscribed
    fn watch(&self) -> Running {
        let mut watch = Running::of(self.spawn_opi(&["--json", "session", "watch"]));
        // Its first line is the snapshot, sent once subscribed
        assert!(
            watch
                .within(ISSUE_BOUND, |line| line.starts_with(r#"{"snapshot":"#))
                .is_some(),
            "watch never subscribed\n{}",
            self.logs()
        );
        watch
    }

    /// opi-hub logs for failure message
    fn logs(&self) -> String {
        let mut text = String::new();
        for name in [HUB_LOG_FILE, HUB_OUTPUT_LOG] {
            let path = self.log_dir().join(name);
            // String write cannot fail
            let _ = writeln!(
                text,
                "--- {}\n{}",
                path.display(),
                std::fs::read_to_string(&path).unwrap_or_default()
            );
        }
        text
    }
}

/// Exchange lines of a hub log text, each from its timing tag on
fn exchanges(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.find(EXCHANGE_LINE).map(|at| line[at..].to_owned()))
        .collect()
}

/// Exchange line of command with outcome
fn is_exchange(line: &str, command: &str, outcome: &str) -> bool {
    let has = |word: String| line.split(' ').any(|part| part == word);
    has(format!("command={command}")) && has(format!("outcome={outcome}"))
}

/// Watch line of an issued operation of kind
fn is_issued(line: &str, kind: Method) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    if value["method"] != Notification::SessionOperation.name() {
        return false;
    }
    serde_json::from_value::<SessionOperationParams>(value["params"].clone()).is_ok_and(|params| {
        params.phase == OperationPhase::Issued && params.operation.kind == Lenient::Known(kind)
    })
}

/// Member names of a JSON object, sorted
fn members(value: &Value) -> Vec<&str> {
    let mut names: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    names
}

#[test]
fn with_no_hub_status_starts_none_and_probe_list_starts_one_that_outlives_it_and_is_reused() {
    let install = Install::new(Hub::Real);

    // opi-hub status and stop never start a hub
    for command in [["hub", "status"], ["hub", "stop"]] {
        let mut args = vec!["--json"];
        args.extend(command);
        let output = install.opi(&args);
        assert_eq!(code(&output), Some(3), "{output:?}");
        assert_eq!(error_name(&output), "hub_not_running");
    }
    assert!(install.record().is_none());
    assert!(install.hubs().is_empty());

    // Probe list starts one that outlives command
    let output = install.opi(&["--json", "probe", "list"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let probes = document(&output)["result"]["probes"].clone();
    assert_eq!(probes[0]["selector"], "scripted-probe", "{probes}");
    let record = install.record().expect("the Hub published its record");
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    assert_eq!(install.hubs(), [pid]);

    // Next commands reuse it
    let output = install.opi(&["--json", "hub", "status"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(document(&output)["result"]["pid"], pid);
    let output = install.opi(&["--json", "probe", "list"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let output = install.opi(&["--json", "hub", "start"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let started = document(&output);
    assert_eq!(started["result"]["started"], false);
    assert_eq!(started["result"]["pid"], pid);
    assert_eq!(install.hubs(), [pid]);

    // Nothing live, stop needs no terminal or yes flag
    let output = install.opi(&["--json", "hub", "stop"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert_eq!(result["sessions_closed"], 0);
    assert_eq!(
        members(&result),
        ["endpoint", "sessions_closed"],
        "{result}"
    );
    assert!(install.record().is_none());
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

// Forced stop of a hub that answers adds forced and ends it
#[test]
fn a_forced_stop_of_an_answering_hub_reports_forced_and_ends_it() {
    let install = Install::new(Hub::Real);
    let output = install.opi(&["--json", "probe", "list"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let record = install.record().expect("the Hub published its record");
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    assert_eq!(install.hubs(), [pid]);

    let output = install.opi(&["--json", "hub", "stop", "--force", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    // The hub took the token this client read (a wrong one is refused)
    #[cfg(not(windows))]
    assert!(
        !common::hub::stderr(&output).contains("no operator token"),
        "{output:?}"
    );
    let result = document(&output)["result"].clone();
    assert_eq!(
        members(&result),
        ["cutting", "endpoint", "forced", "sessions_closed"],
        "{result}"
    );
    assert_eq!(result["cutting"], serde_json::json!([]), "{result}");
    assert_eq!(result["forced"], true, "{result}");
    assert_eq!(result["sessions_closed"], 0, "{result}");
    assert_eq!(result["endpoint"], record["endpoint"], "{result}");
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
    assert!(install.record().is_none());
}

#[test]
fn two_commands_at_once_leave_one_hub() {
    let install = Install::new(Hub::Real);
    let outputs: Vec<Output> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| install.opi(&["--json", "hub", "start"])))
            .collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    let documents: Vec<Value> = outputs
        .iter()
        .map(|output| {
            assert_eq!(code(output), Some(0), "{output:?}\n{}", install.logs());
            document(output)
        })
        .collect();
    let record = install.record().expect("the Hub published its record");
    for document in &documents {
        assert_eq!(document["result"]["pid"], record["pid"], "{document}");
    }
    let started = documents
        .iter()
        .filter(|document| document["result"]["started"] == true)
        .count();
    assert_eq!(started, 1, "{documents:?}");
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    assert!(
        install.wait_for_hubs(|hubs| hubs == [pid]),
        "{:?}",
        install.hubs()
    );
    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

/// Start that waited for start lock uses opi-hub started meanwhile
#[test]
fn a_start_that_waited_for_the_lock_uses_the_hub_started_meanwhile() {
    let install = Install::new(Hub::Real);
    std::fs::create_dir_all(&install.data).unwrap();
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(install.data.join(START_LOCK_FILE))
        .unwrap();
    lock.try_lock().unwrap();
    let output = std::thread::scope(|scope| {
        let start = scope.spawn(|| install.opi(&["--json", "hub", "start"]));
        std::thread::sleep(LOCK_SETTLE);
        assert!(
            !start.is_finished(),
            "opi-cli did not wait for the start lock"
        );
        install.launch("opi-hub", &[]);
        install.wait_for_record();
        drop(lock);
        start.join().unwrap()
    });
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let result = document(&output)["result"].clone();
    let pid = install.record().unwrap()["pid"].clone();
    assert_eq!(result["started"], false, "{result}");
    assert_eq!(result["pid"], pid, "{result}");
    // opi-cli opens its output log only when it launches a hub
    assert!(
        !install.log_dir().join(HUB_OUTPUT_LOG).exists(),
        "{}",
        install.logs()
    );
    let pid = u32::try_from(pid.as_u64().unwrap()).unwrap();
    assert_eq!(install.hubs(), [pid]);
    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

#[test]
fn a_discovery_record_with_only_started_at_is_not_read() {
    let install = Install::new(Hub::Real);
    // Key in the run folder, so a read record dial reaches closed port
    let _key = run_folder_key(&install.data);
    let url = dead_wss_url();
    // All members current but start time, old key alone keeps it unread
    let record = serde_json::json!({
        "pid": std::process::id(),
        "endpoint": url,
        "api_version": opi_protocol::RPC_API_VERSION,
        "started_at": 1,
    });
    std::fs::write(install.data.join(DISCOVERY_FILE), record.to_string()).unwrap();
    let output = install.opi(&["--json", "hub", "status"]);
    assert_eq!(code(&output), Some(3), "{output:?}");
    // A read record would name the dead listener: hub_unreachable
    assert_eq!(error_name(&output), "hub_not_running", "{output:?}");
    assert!(install.hubs().is_empty());
}

#[test]
fn an_override_never_starts_a_hub_and_a_dead_one_exits_3() {
    let install = Install::new(Hub::Real);
    // A key in the run folder, so the dial reaches the closed port
    let _key = run_folder_key(&install.data);
    let url = dead_wss_url();
    for command in [["probe", "list"], ["hub", "start"]] {
        let mut args = vec!["--json", "--hub", url.as_str()];
        args.extend(command);
        let output = install.opi(&args);
        assert_eq!(code(&output), Some(3), "{output:?}");
        assert_eq!(error_name(&output), "hub_unreachable");
        let mut args = vec!["--json"];
        args.extend(command);
        let output = install.opi_with(&args, &[("OPI_HUB_URL", &url)]);
        assert_eq!(code(&output), Some(3), "{output:?}");
        assert_eq!(error_name(&output), "hub_unreachable");
    }
    assert!(install.record().is_none());
    assert!(install.hubs().is_empty());
}

#[test]
fn an_override_that_never_answers_the_handshake_exits_3_within_the_connect_bound() {
    // Bound, never accepted, TCP connects without TLS handshake
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = wss_url(listener.local_addr().unwrap());
    // A key in the run folder, so the dial reaches the handshake
    let data = common::temp_dir();
    let _key = run_folder_key(data.path());
    let data = data.path().to_str().unwrap();
    for command in [["hub", "status"], ["probe", "list"]] {
        let mut args = vec!["--json", "--hub", url.as_str()];
        args.extend(command);
        let started = Instant::now();
        let output = common::opi(&args, &[("OPI_HUB_DATA_DIR", data)]);
        let took = started.elapsed();
        assert_eq!(code(&output), Some(3), "{output:?}");
        assert_eq!(error_name(&output), "hub_unreachable");
        assert!(
            took >= CONNECT_BOUND && took < CONNECT_BOUND + Duration::from_secs(5),
            "{command:?} took {took:?}"
        );
    }
    drop(listener);
}

#[test]
fn a_hub_that_does_not_answer_in_time_exits_3_names_its_log_and_keeps_starting() {
    let install = Install::new(Hub::Fake("silent"));
    let started = Instant::now();
    let output = install.opi(&["--json", "probe", "list"]);
    assert!(started.elapsed() >= HUB_START_TIMEOUT);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_still_starting");
    assert_own(&error);
    let log = install.log_dir().join(HUB_OUTPUT_LOG);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(&log.display().to_string()), "{message}");
    assert!(message.contains("still starting"), "{message}");
    // Left running for next command
    assert_eq!(install.hubs().len(), 1);
}

#[test]
fn a_started_hub_that_never_completes_the_handshake_keeps_starting() {
    // Takes TCP and never speaks TLS, so start polls it to the deadline
    let install = Install::new(Hub::Fake("hang"));
    let started = Instant::now();
    let output = install.opi(&["--json", "probe", "list"]);
    assert!(started.elapsed() >= HUB_START_TIMEOUT);
    assert_eq!(code(&output), Some(3), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "hub_still_starting");
    assert_eq!(install.hubs().len(), 1);
}

#[test]
fn a_hub_that_exits_before_it_answers_exits_3_and_its_output_is_in_the_log() {
    let install = Install::new(Hub::Fake("fail"));
    let output = install.opi(&["--json", "probe", "list"]);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_exited", "{error}");
    assert_own(&error);
    let log = install.log_dir().join(HUB_OUTPUT_LOG);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains(&log.display().to_string()),
        "{error}"
    );
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("the catalog does not load"), "{text}");
    // Cause shown in the message itself
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("Its last output: "),
        "{error}"
    );
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("the catalog does not load"),
        "{error}"
    );
}

#[test]
fn opi_hub_is_found_on_path_when_none_is_next_to_opi() {
    let install = Install::new(Hub::Real);
    // Build dir opi-cli has no hub beside it
    let path = std::env::join_paths(
        std::iter::once(install.dir.path().to_path_buf())
            .chain(std::env::split_paths(&system_path())),
    )
    .unwrap();
    let mut vars = install.vars.clone();
    vars.retain(|(name, _)| name != "PATH");
    vars.push(("PATH".to_owned(), path));
    let opi = Path::new(env!("CARGO_BIN_EXE_opi"));
    let output = run(opi, &["hub", "start"], &vars);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    assert!(output.stderr.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("started opi-hub\n"), "{text}");
    assert_eq!(install.hubs().len(), 1);
    assert_eq!(code(&run(opi, &["hub", "stop"], &vars)), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

/// Plain stop on a hub that answers and stays, past the stop wait
#[test]
fn a_hub_that_answers_stop_and_stays_is_still_running_after_the_stop_wait() {
    let install = Install::new(Hub::Fake("answer"));
    install.launch("opi-hub", &[]);
    let record = install.wait_for_record();
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    let started = Instant::now();
    let output = install.opi(&["--json", "hub", "stop"]);
    let took = started.elapsed();
    assert_record_left_after_the_stop_wait(&output, took);
    assert!(
        common::hub::stderr(&output)
            .lines()
            .all(|line| !line.starts_with("opi: warning:")),
        "an accepting Hub gets no warning: {output:?}"
    );
    assert_eq!(install.shutdown_params(), ["null"]);
    assert_eq!(install.hubs(), [pid], "the fake Hub still runs");
}

/// --force on old-shape opi-hub: forced stop, same wait, one warning
#[test]
fn force_sends_a_forced_shutdown_waits_the_same_bound_and_warns_once() {
    let install = Install::new(Hub::Fake("answer"));
    install.launch("opi-hub", &[("OPI_FAKE_HUB_BUDGETS", "old")]);
    let record = install.wait_for_record();
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    let started = Instant::now();
    let output = install.opi(&["--json", "hub", "stop", "--force", "--yes"]);
    let took = started.elapsed();
    assert_record_left_after_the_stop_wait(&output, took);
    let warnings = common::hub::stderr(&output)
        .lines()
        .filter(|line| line.starts_with("opi: warning:"))
        .count();
    assert_eq!(warnings, 1, "{output:?}");
    assert_eq!(install.shutdown_params(), [r#"{"force":true}"#]);
    assert_eq!(install.hubs(), [pid], "nothing was killed");
}

/// Refused stop: hub message, client failure code, hub still answers
#[test]
fn a_refused_stop_prints_the_hubs_message_and_leaves_it_running() {
    let install = Install::new(Hub::Fake("answer"));
    install.launch("opi-hub", &[("OPI_FAKE_HUB_SHUTDOWN", "refuse")]);
    let record = install.wait_for_record();
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    let output = install.opi(&["hub", "stop"]);
    assert_eq!(code(&output), Some(11), "{output:?}");
    let text = common::hub::stderr(&output);
    assert!(text.contains("flash in progress"), "{text}");
    assert!(
        !text.contains("hub_still_running")
            && !text.contains("still runs")
            && !text.contains("has not removed its record"),
        "{text}"
    );
    assert_eq!(install.shutdown_params(), ["null"]);
    let status = install.opi(&["--json", "hub", "status"]);
    assert_eq!(code(&status), Some(0), "{status:?}");
    assert_eq!(install.hubs(), [pid]);
}

/// Worker holds a read past Shutdown: stop waits for the hub to end,
/// the held read answers aborted, target state uncertain
#[test]
fn a_stop_waits_for_the_hub_to_end_a_held_read() {
    let mut install = Install::new(Hub::Real);
    install.vars.push((TIMING_ENV.to_owned(), "1".into()));
    let never = install.dir.path().join("never-released");
    install.worker_args(&["slow-read", "--hold-read", &never.to_string_lossy()]);
    attach_one(&install);
    let mut watch = install.watch();
    let held = install.spawn_opi(&["--json", "mem", "read", "0x20000000", "4"]);
    assert!(
        watch
            .within(ISSUE_BOUND, |line| is_issued(line, Method::DebugReadMemory))
            .is_some(),
        "read not issued\n{}",
        install.logs()
    );
    let started = Instant::now();
    let output = install.opi(&["--json", "hub", "stop", "--yes"]);
    let took = started.elapsed();
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    assert!(
        !common::hub::stderr(&output).contains("hub_still_running"),
        "{output:?}"
    );
    assert!(took < opi_cli::life::hub_stop_wait(), "{took:?}");
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
    let read = held.wait_with_output().unwrap();
    let error = document(&read)["error"].clone();
    assert_eq!(error["data"]["code"], "aborted", "{read:?}");
    assert_eq!(error["data"]["target_state_uncertain"], true, "{read:?}");
    // Field values are unused, only the command name counts
    let reading = WorkerCommand::ReadMemory {
        address: 0,
        length: 0,
        access_width: None,
    };
    // The read reached the worker before the stop
    assert!(
        install
            .exchange_lines()
            .iter()
            .any(|line| is_exchange(line, reading.name(), "aborted")),
        "{}",
        install.logs()
    );
}

/// Second case: a poll exchange in flight when the stop comes
#[test]
fn a_stop_waits_for_the_hub_to_end_a_hung_status_poll() {
    let mut install = Install::new(Hub::Real);
    install.vars.push((TIMING_ENV.to_owned(), "1".into()));
    let commands = install.dir.path().join("worker-commands.log");
    install.worker_args(&["status-hang", "--command-log", commands.to_str().unwrap()]);
    attach_one(&install);
    // The worker hangs status polls only once the core runs
    let run = install.opi(&["--json", "debug", "run"]);
    assert_eq!(code(&run), Some(0), "{run:?}\n{}", install.logs());
    let ran = WorkerCommand::Run.name();
    assert!(
        install.wait_for_exchange(ran, "ok"),
        "no run\n{}",
        install.logs()
    );
    // The worker logs a command, in lower case, before it hangs on it
    let deadline = Instant::now() + LOG_BOUND;
    while !common::hub::log_lines(&commands)
        .iter()
        .skip_while(|line| *line != "run")
        .any(|line| line == "status")
    {
        assert!(Instant::now() < deadline, "no status poll after the run");
        std::thread::sleep(Duration::from_millis(50));
    }
    let started = Instant::now();
    let output = install.opi(&["--json", "hub", "stop", "--yes"]);
    let took = started.elapsed();
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    assert!(
        !common::hub::stderr(&output).contains("hub_still_running"),
        "{output:?}"
    );
    assert!(took < opi_cli::life::hub_stop_wait(), "{took:?}");
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
    // The poll after the run was in flight and the stop ended it
    let lines = install.exchange_lines();
    let after_run: Vec<&String> = lines
        .iter()
        .skip_while(|line| !is_exchange(line, ran, "ok"))
        .collect();
    let status = WorkerCommand::Status.name();
    let polls = |outcome| {
        after_run
            .iter()
            .filter(|line| is_exchange(line, status, outcome))
            .count()
    };
    assert!(
        polls("aborted") == 1 && polls("timeout") == 0,
        "{}",
        install.logs()
    );
}

/// A killed run folder and its processes go, a live one stays
#[test]
fn a_new_install_sweeps_only_the_folders_of_ended_test_runs() {
    let live = Install::new(Hub::Fake("silent"));
    live.launch("opi-hub", &[]);
    // A child holds the dead folder id until its setup is done
    let mut holder = std::process::Command::new(example("fake_hub"))
        .env("OPI_HUB_DATA_DIR", live.dir.path().join("holder"))
        .env("OPI_FAKE_HUB", "silent")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let dead = Install::named(Hub::Fake("silent"), holder.id());
    dead.launch("opi-hub", &[]);
    let both =
        live.wait_for_hubs(|hubs| hubs.len() == 1) && dead.wait_for_hubs(|hubs| hubs.len() == 1);
    // Ended before any assert, so no sweep or drop reaches it
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(both, "{}", dead.dir.path().display());
    let _sweeper = Install::new(Hub::Fake("answer"));
    assert!(!dead.dir.path().exists(), "{}", dead.dir.path().display());
    assert!(ours(dead.dir.path()).is_empty(), "dead run process left");
    assert!(live.dir.path().exists());
    assert_eq!(live.processes().len(), 1, "live run process ended");
}

/// Session command warns once without budgets, never with them
#[test]
fn a_session_command_warns_once_against_a_hub_without_budgets_and_never_with_them() {
    for budgets in [false, true] {
        let install = Install::new(Hub::Fake("answer"));
        let extra: &[(&str, &str)] = if budgets {
            &[]
        } else {
            &[("OPI_FAKE_HUB_BUDGETS", "old")]
        };
        install.launch("opi-hub", extra);
        install.wait_for_record();
        let output = install.opi(&["--json", "session", "list"]);
        assert_eq!(code(&output), Some(0), "budgets {budgets}: {output:?}");
        assert_eq!(
            common::hub::warnings(&output),
            usize::from(!budgets),
            "budgets {budgets}: {output:?}"
        );
    }
}

/// Start the hub and open one session on the scripted probe
fn attach_one(install: &Install) {
    let output = install.opi(&["--json", "session", "attach", "--target", "STM32F072RB"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
}

/// A stop that waited the whole stop wait and still found the record
fn assert_record_left_after_the_stop_wait(output: &Output, took: Duration) {
    let wait = opi_cli::life::hub_stop_wait();
    assert_eq!(code(output), Some(3), "{output:?}");
    let error = document(output)["error"].clone();
    assert_eq!(error["name"], "hub_still_running", "{error}");
    assert_own(&error);
    let named = format!(
        "has not removed its record after {:.1} s.",
        wait.as_secs_f64()
    );
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(&named), "{error}");
    assert!(!message.contains("still runs"), "{error}");
    assert!(
        took >= wait,
        "returned after {took:?}, before the {wait:?} wait"
    );
    assert!(took < wait + STOP_SLACK, "returned after {took:?}");
}

/// Own failure category: code, reason, action and flag each null
fn assert_own(error: &Value) {
    for name in ["code", "reason", "action", "target_state_uncertain"] {
        assert!(
            error.get(name).is_some_and(Value::is_null),
            "{name}: {error}"
        );
    }
}

/// Force ends running hub that does not answer
#[test]
fn force_ends_a_hung_hub_only_after_a_yes_and_removes_its_files() {
    let install = Install::new(Hub::Fake("hang"));
    install.launch("opi-hub", &[]);
    let record = install.wait_for_record();
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    assert_eq!(install.hubs(), [pid]);

    // Status and stop report no answer, nothing changed
    for command in [["hub", "status"], ["hub", "stop"]] {
        let mut args = vec!["--json"];
        args.extend(command);
        let output = install.opi(&args);
        assert_eq!(code(&output), Some(3), "{output:?}");
        let error = document(&output)["error"].clone();
        assert_eq!(error["name"], "hub_unreachable");
        assert!(
            error["message"].as_str().unwrap().contains("--force"),
            "{error}"
        );
    }

    // No terminal and no yes flag, refused and nothing ended
    let output = install.opi(&["--json", "hub", "stop", "--force"]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(error_name(&output), "confirmation_needed");
    // The question's full stop gives way to the no-terminal reason
    let cut = FLASH_CUT.trim_end_matches('.');
    assert!(format!("{output:?}").contains(cut), "{output:?}");
    assert!(!format!("{output:?}").contains(".;"), "{output:?}");
    assert!(!format!("{output:?}").contains("no record"), "{output:?}");
    assert_eq!(install.hubs(), [pid]);

    // Token of the recorded hub goes with its record
    let token = install.data.join(opi_protocol::OPERATOR_TOKEN_FILE);
    std::fs::write(&token, "left by the hung hub").unwrap();
    let output = install.opi(&["--json", "hub", "stop", "--force", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert_eq!(result["killed"], true);
    assert_eq!(result["pid"], pid);
    assert_eq!(result["removed"].as_array().unwrap().len(), 3, "{result}");
    assert!(!token.exists(), "{result}");
    assert_eq!(
        members(&result),
        ["endpoint", "killed", "pid", "removed"],
        "{result}"
    );
    assert!(install.hubs().is_empty());
    assert!(install.record().is_none());
    assert!(!install.data.join(HUB_LOCK_FILE).exists());
}

/// Force on terminal ends hung hub after yes
#[cfg(target_os = "linux")]
#[test]
fn force_on_a_terminal_ends_a_hung_hub_after_the_yes() {
    let install = Install::new(Hub::Fake("hang"));
    install.launch("opi-hub", &[]);
    let record = install.wait_for_record();
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    let output = force_stop_on_a_terminal(&install, || {});
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert_eq!(result["killed"], true, "{result}");
    assert_eq!(result["pid"], pid);
    assert_eq!(result["removed"].as_array().unwrap().len(), 2, "{result}");
    assert_eq!(
        members(&result),
        ["endpoint", "killed", "pid", "removed"],
        "{result}"
    );
    assert!(install.hubs().is_empty());
    assert!(install.record().is_none());
    assert!(!install.data.join(HUB_LOCK_FILE).exists());
}

/// opi-hub ended during question, nothing killed and files removed
#[cfg(target_os = "linux")]
#[test]
fn force_on_a_terminal_kills_nothing_when_the_hub_ended_during_the_question() {
    let install = Install::new(Hub::Fake("hang"));
    install.launch("opi-hub", &[]);
    let record = install.wait_for_record();
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    let output = force_stop_on_a_terminal(&install, || {
        // Killed and not reaped, so its pid stays taken until drop
        install.launched.lock().unwrap()[0].kill().unwrap();
        wait_for_zombie(pid);
    });
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert_eq!(result["killed"], false, "{result}");
    assert_eq!(result["pid"], pid);
    assert_eq!(result["removed"].as_array().unwrap().len(), 2, "{result}");
    assert_eq!(
        members(&result),
        ["endpoint", "killed", "pid", "removed"],
        "{result}"
    );
    assert!(install.record().is_none());
    assert!(!install.data.join(HUB_LOCK_FILE).exists());
}

/// opi-hub ended before the stop, nothing asked or killed and files removed
#[test]
fn force_removes_the_files_of_a_hub_that_ended_without_asking() {
    let install = Install::new(Hub::Fake("hang"));
    install.launch("opi-hub", &[]);
    let record = install.wait_for_record();
    let pid = record["pid"].as_u64().unwrap();
    {
        let mut launched = install.launched.lock().unwrap();
        launched[0].kill().unwrap();
        launched[0].wait().unwrap();
    }
    let output = install.opi(&["hub", "stop", "--force"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("opi-hub pid {pid} was no longer running; removed its stale files\n")
    );
    assert!(install.record().is_none());
    assert!(!install.data.join(HUB_LOCK_FILE).exists());
}

/// Force stop with terminal on stdin, run between, then answer yes
#[cfg(target_os = "linux")]
fn force_stop_on_a_terminal(install: &Install, between: impl FnOnce()) -> Output {
    use std::io::Write as _;
    let (leader, follower) = common::terminal_stdin();
    let args = ["--json", "hub", "stop", "--force"];
    let program = install.program("opi");
    let mut command = common::command(&program, &args, &install.vars);
    command.stdin(follower);
    let mut child = spawn_fresh(&mut command);
    // Only child holds opi-cli side of terminal
    drop(command);
    let stderr = common::stdout_lines(child.stderr.take().unwrap());
    let question = common::line_until(&stderr, common::RUN_BOUND, |line| line.ends_with(FLASH_CUT));
    assert!(question.is_ok(), "no question on stderr: {question:?}");
    between();
    let mut answer = std::fs::File::from(leader);
    answer.write_all(b"y\n").unwrap();
    // Terminal stays open until opi-cli has exited
    let output = common::output_within(child, &program, &args);
    drop(answer);
    output
}

/// Wait until pid reads as zombie, ended but not reaped
#[cfg(target_os = "linux")]
fn wait_for_zombie(pid: u32) {
    use sysinfo::{Pid, ProcessesToUpdate, System};
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    let deadline = Instant::now() + END_BOUND;
    loop {
        system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        if system
            .process(pid)
            .is_some_and(|process| process.status() == sysinfo::ProcessStatus::Zombie)
        {
            return;
        }
        assert!(Instant::now() < deadline, "pid {pid} is not a zombie");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The step of a forced stop refused at a pid that is not the recorded hub
fn delete_step(install: &Install) -> String {
    format!(
        ". If the opi-hub of that record no longer runs, delete {}.",
        install.data.join(DISCOVERY_FILE).display()
    )
}

#[test]
fn force_refuses_a_process_that_is_not_the_recorded_hub() {
    // Other program at recorded pid
    let install = Install::new(Hub::Fake("hang"));
    std::fs::copy(example("fake_hub"), install.program("not-a-hub")).unwrap();
    install.launch("not-a-hub", &[]);
    install.wait_for_record();
    let output = install.opi(&["--json", "hub", "stop", "--force", "--yes"]);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "not_the_hub");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("not opi-hub"), "{error}");
    assert!(message.ends_with(&delete_step(&install)), "{message}");
    assert_eq!(install.processes().len(), 1, "nothing was ended");
    assert!(install.record().is_some());

    // opi-hub start time 1 h off record, pid reused
    let install = Install::new(Hub::Fake("hang"));
    install.launch("opi-hub", &[("OPI_FAKE_HUB_SKEW_MS", "3600000")]);
    install.wait_for_record();
    let output = install.opi(&["--json", "hub", "stop", "--force", "--yes"]);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "not_the_hub");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(" ms, but the record says "), "{error}");
    assert!(message.ends_with(&delete_step(&install)), "{message}");
    assert_eq!(install.hubs().len(), 1, "nothing was ended");

    // Override names no recorded process, force refused
    let output = install.opi(&["--json", "--hub", CLOSED_URL, "hub", "stop", "--force"]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(error_name(&output), "usage");
}

/// Auto-start leaves hung hub, new hub takes stale lock and record
#[test]
fn auto_start_over_a_hung_recorded_hub_starts_a_new_one_and_leaves_the_hung_one() {
    let install = Install::new(Hub::Real);
    std::fs::copy(example("fake_hub"), install.program("hung-hub")).unwrap();
    install.launch("hung-hub", &[("OPI_FAKE_HUB", "hang")]);
    let record = install.wait_for_record();
    let hung = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();

    let (output, total, steps) = install.opi_with_steps(&["--json", "probe", "list"], hung);
    let accepted =
        std::fs::read_to_string(install.data.join(HUNG_ACCEPTED_FILE)).unwrap_or_default();
    let report = format!(
        "total {total:?}: {steps}, hung Hub accepted {} connects\n{output:?}\n{}",
        accepted.trim(),
        install.logs()
    );
    assert_eq!(code(&output), Some(0), "{report}");
    assert!(total < HUB_START_TIMEOUT, "{report}");
    let record = install.record().expect("the new Hub published its record");
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    assert_ne!(pid, hung);
    assert_eq!(install.hubs(), [pid]);
    assert!(
        install
            .processes()
            .iter()
            .any(|(process, _)| *process == hung),
        "the hung Hub still runs: {:?}",
        install.processes()
    );

    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

/// Auto-start tries hung record once, new hub stale check adds one
#[test]
fn auto_start_does_not_poll_the_hung_recorded_hub_again() {
    let install = Install::new(Hub::Real);
    std::fs::copy(example("fake_hub"), install.program("hung-hub")).unwrap();
    install.launch("hung-hub", &[("OPI_FAKE_HUB", "hang")]);
    let record = install.wait_for_record();
    let hung = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();

    let output = install.opi(&["--json", "probe", "list"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let record = install.record().expect("the new Hub published its record");
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    assert_ne!(pid, hung);
    let accepted = std::fs::read_to_string(install.data.join(HUNG_ACCEPTED_FILE))
        .expect("the hung Hub counts its accepted connections");
    let accepted: u32 = accepted.trim().parse().unwrap();
    assert!(accepted <= MOST_HUNG_CONNECTS, "{accepted} connects");

    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

/// Start with values flag passes it once and leaves running hub alone
#[test]
fn hub_start_with_log_values_starts_a_hub_that_saves_values() {
    let install = Install::new(Hub::Real);
    let output = install.opi(&["--json", "hub", "start", "--log-values"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let result = document(&output)["result"].clone();
    assert_eq!(result["started"], true, "{result}");
    assert_eq!(result["log_values_passed"], true, "{result}");
    let pid = result["pid"].clone();
    assert!(install.wait_for_log(SAVES_VALUES), "{}", install.logs());
    assert!(
        !install.logs().contains(LEAVES_VALUES_OUT),
        "{}",
        install.logs()
    );

    let output = install.opi(&["--json", "hub", "start", "--log-values"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert_eq!(result["started"], false, "{result}");
    assert_eq!(result["log_values_passed"], false, "{result}");
    assert_eq!(result["pid"], pid);
    let output = install.opi(&["hub", "start", "--log-values"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(text.lines().any(|line| line == NO_EFFECT), "{text}");
    assert_eq!(install.hubs().len(), 1);

    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

/// Start with takeover flag passes it once, leaves running hub alone
/// Both flags given: each effect said, the values texts as with one
#[test]
fn hub_start_with_allow_unattended_takeover_starts_a_hub_that_allows_it() {
    let install = Install::new(Hub::Real);
    let flag = "--allow-unattended-takeover";
    let output = install.opi(&["--json", "hub", "start", flag]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let result = document(&output)["result"].clone();
    assert_eq!(result["started"], true, "{result}");
    assert_eq!(result["allow_unattended_takeover_passed"], true, "{result}");
    assert!(result.get("log_values_passed").is_none(), "{result}");
    let pid = result["pid"].clone();
    assert!(
        install.wait_for_log(ALLOWS_UNATTENDED),
        "{}",
        install.logs()
    );
    assert!(
        !install.logs().contains(REFUSES_UNATTENDED),
        "{}",
        install.logs()
    );

    let output = install.opi(&["--json", "hub", "start", flag]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert_eq!(result["started"], false, "{result}");
    assert_eq!(
        result["allow_unattended_takeover_passed"], false,
        "{result}"
    );
    assert_eq!(result["pid"], pid);
    let output = install.opi(&["hub", "start", "--log-values", flag]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    let lines: Vec<&str> = text.lines().take(3).collect();
    assert_eq!(
        lines,
        [
            "opi-hub was already running",
            NO_EFFECT,
            NO_EFFECT_UNATTENDED
        ],
        "{text}"
    );
    assert_eq!(install.hubs().len(), 1);

    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
    let output = install.opi(&["hub", "start", "--log-values", flag]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert_eq!(
        text.lines().next(),
        Some(
            "started opi-hub (session files save memory and register values; \
             any client may take a session with no person asking)"
        ),
        "{text}"
    );
    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

/// Start without values flag keeps the default, values left out
#[test]
fn hub_start_without_log_values_starts_a_hub_that_leaves_values_out() {
    let install = Install::new(Hub::Real);
    let output = install.opi(&["--json", "hub", "start"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let result = document(&output)["result"].clone();
    assert_eq!(result["started"], true, "{result}");
    assert!(result.get("log_values_passed").is_none(), "{result}");
    assert!(
        result.get("allow_unattended_takeover_passed").is_none(),
        "{result}"
    );
    assert!(
        install.wait_for_log(LEAVES_VALUES_OUT),
        "{}",
        install.logs()
    );
    assert!(
        install.wait_for_log(REFUSES_UNATTENDED),
        "{}",
        install.logs()
    );
    assert!(
        !install.logs().contains(ALLOWS_UNATTENDED),
        "{}",
        install.logs()
    );
    assert!(!install.logs().contains(SAVES_VALUES), "{}", install.logs());
    let output = install.opi(&["hub", "start"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert_eq!(
        text.lines().next(),
        Some("opi-hub was already running"),
        "{text}"
    );
    assert!(!text.lines().any(|line| line == NO_EFFECT), "{text}");
    assert!(
        !text.lines().any(|line| line == NO_EFFECT_UNATTENDED),
        "{text}"
    );
    let output = install.opi(&["--json", "hub", "start"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert!(result.get("log_values_passed").is_none(), "{result}");

    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

/// Auto-start never passes the values flag
#[test]
fn auto_start_starts_a_hub_that_leaves_values_out() {
    let install = Install::new(Hub::Real);
    let output = install.opi(&["--json", "probe", "list"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    assert!(
        install.wait_for_log(LEAVES_VALUES_OUT),
        "{}",
        install.logs()
    );
    assert!(!install.logs().contains(SAVES_VALUES), "{}", install.logs());

    assert_eq!(code(&install.opi(&["hub", "stop"])), Some(0));
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

#[test]
fn with_no_hub_doctor_starts_one_and_reports_the_scripted_probe() {
    let install = Install::new(Hub::Real);

    // Doctor starts opi-hub if none answers, as probe list does
    let output = install.opi(&["--json", "hub", "doctor"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let findings = document(&output)["result"]["findings"].clone();
    assert_eq!(findings[0]["kind"], "ok", "{findings}");
    let record = install.record().expect("the Hub published its record");
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    assert_eq!(install.hubs(), [pid]);

    let output = install.opi(&["--json", "hub", "stop"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

// Operator token the fake hub writes and checks (test value)
const FAKE_OPERATOR_TOKEN: &str =
    "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";

/// --force sends the token the hub wrote, cut flashes print one line
/// each and --json carries cutting as the hub sent it
#[test]
fn a_forced_stop_sends_the_operator_token_and_names_each_cut_flash() {
    let install = Install::new(Hub::Fake("answer"));
    install.launch(
        "opi-hub",
        &[
            ("OPI_FAKE_HUB_TOKEN", FAKE_OPERATOR_TOKEN),
            ("OPI_FAKE_HUB_STOPS", "1"),
        ],
    );
    install.wait_for_record();
    let output = install.opi(&["hub", "stop", "--force", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        install.shutdown_params(),
        [format!(
            r#"{{"force":true,"operator_token":"{FAKE_OPERATOR_TOKEN}"}}"#
        )]
    );
    let text = common::hub::stdout(&output);
    let cut: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("cut flash: "))
        .collect();
    assert_eq!(
        cut,
        [
            "cut flash: session sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e: STM32F072RB on stlink:0, last progress program 1024/4096 bytes; target state uncertain",
            "cut flash: session sess-00000000000000000000000000000001: - on jlink:0, no progress reported; target state uncertain",
        ],
        "{output:?}"
    );
    assert!(
        !common::hub::stderr(&output).contains("no operator token"),
        "{output:?}"
    );

    let install = Install::new(Hub::Fake("answer"));
    install.launch(
        "opi-hub",
        &[
            ("OPI_FAKE_HUB_TOKEN", FAKE_OPERATOR_TOKEN),
            ("OPI_FAKE_HUB_STOPS", "1"),
        ],
    );
    install.wait_for_record();
    let output = install.opi(&["--json", "hub", "stop", "--force", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert_eq!(
        members(&result),
        ["cutting", "endpoint", "forced", "sessions_closed"],
        "{result}"
    );
    assert_eq!(result["cutting"].as_array().unwrap().len(), 2, "{result}");
    assert_eq!(result["cutting"][0]["probe"]["serial"], "S1", "{result}");
    assert_eq!(result["sessions_closed"], 2, "{result}");
}

/// No readable token, missing or a directory on every OS: says so on
/// stderr, sends force alone, a `not_holder` refusal names sessions
#[test]
fn a_forced_stop_with_no_readable_token_says_so_and_sends_force_alone() {
    for directory in [false, true] {
        let install = Install::new(Hub::Fake("answer"));
        install.launch("opi-hub", &[("OPI_FAKE_HUB_SHUTDOWN", "not_holder")]);
        install.wait_for_record();
        let token = install.data.join(opi_protocol::OPERATOR_TOKEN_FILE);
        if directory {
            std::fs::create_dir(&token).unwrap();
        }
        let output = install.opi(&["hub", "stop", "--force", "--yes"]);
        assert_eq!(code(&output), Some(11), "{directory}: {output:?}");
        assert_eq!(
            install.shutdown_params(),
            [r#"{"force":true}"#],
            "{directory}"
        );
        let text = common::hub::stderr(&output);
        assert!(
            text.contains(&format!("opi: no operator token at {} (", token.display())),
            "{directory}: {text}"
        );
        assert!(
            text.contains("opi-hub will force only if this client holds every started flash"),
            "{directory}: {text}"
        );
        assert!(
            text.contains(
                "; the forced stop was refused: this client does not hold session(s) \
                 sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e and sent no operator token"
            ),
            "{directory}: {text}"
        );
        // Install sets OPI_HUB_DATA_DIR: no OS adds a data root note
        assert!(!text.contains("data root override"), "{directory}: {text}");
    }
}

/// A plain stop sends no token even when the hub wrote one
#[test]
fn a_plain_stop_never_sends_the_operator_token() {
    let install = Install::new(Hub::Fake("answer"));
    install.launch(
        "opi-hub",
        &[
            ("OPI_FAKE_HUB_TOKEN", FAKE_OPERATOR_TOKEN),
            ("OPI_FAKE_HUB_STOPS", "1"),
        ],
    );
    install.wait_for_record();
    let output = install.opi(&["--json", "hub", "stop", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(install.shutdown_params(), ["null"]);
    let result = document(&output)["result"].clone();
    assert_eq!(
        members(&result),
        ["endpoint", "sessions_closed"],
        "{result}"
    );
}

/// The fake hub writes its operator token owner-only, as the real hub
#[cfg(unix)]
#[test]
fn the_fake_hub_writes_its_operator_token_owner_only() {
    let install = Install::new(Hub::Fake("answer"));
    install.launch("opi-hub", &[("OPI_FAKE_HUB_TOKEN", FAKE_OPERATOR_TOKEN)]);
    install.wait_for_record();
    let token = install.data.join(opi_protocol::OPERATOR_TOKEN_FILE);
    let mode = opi_crash::test_support::mode(&token).unwrap();
    assert_eq!(mode, 0o600, "{mode:o}");
}

/// Stop line of a watch text feed: column, valid clock, cause, count
fn is_stop_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("-------- -- ") else {
        return false;
    };
    let (time, tail) = rest.split_at(rest.len().min(12));
    let digits = |range: std::ops::Range<usize>| time[range].bytes().all(|b| b.is_ascii_digit());
    time.len() == 12
        && digits(0..2)
        && &time[2..3] == ":"
        && digits(3..5)
        && &time[5..6] == ":"
        && digits(6..8)
        && &time[8..9] == "."
        && digits(9..12)
        && tail.starts_with(" hub stopping: forced=false by connection ")
        && tail.ends_with("; closes 1 session(s)")
}

#[test]
fn a_watch_on_another_connection_prints_the_stop_and_ends_hub_stopped() {
    let install = Install::new(Hub::Real);
    install.worker_args(&["success"]);
    attach_one(&install);
    let text = install.spawn_opi(&["session", "watch"]);
    let json = install.spawn_opi(&["--json", "session", "watch"]);
    // Both watches subscribe before the stop
    std::thread::sleep(HELD_SETTLE);
    let output = install.opi(&["--json", "hub", "stop", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    assert_eq!(
        document(&output)["result"]["sessions_closed"],
        1,
        "{output:?}"
    );

    let text = text.wait_with_output().unwrap();
    assert_eq!(code(&text), Some(0), "{text:?}");
    let stdout = String::from_utf8(text.stdout.clone()).unwrap();
    assert_eq!(
        stdout.lines().filter(|line| is_stop_line(line)).count(),
        1,
        "{text:?}"
    );
    assert!(
        common::hub::stderr(&text).contains("opi-hub stopped: forced=false by connection "),
        "{text:?}"
    );

    let json = json.wait_with_output().unwrap();
    assert_eq!(code(&json), Some(0), "{json:?}");
    let stdout = String::from_utf8(json.stdout.clone()).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines
            .iter()
            .filter(|line| line["method"] == "hub.stopping")
            .count(),
        1,
        "{json:?}"
    );
    let last = lines.last().unwrap();
    assert_eq!(last["result"]["ended"], "hub_stopped", "{last}");
    assert!(
        last["result"]["cause"]
            .as_str()
            .unwrap()
            .starts_with("forced=false by connection "),
        "{last}"
    );
}

/// Install with the account folder rule, no data dir: (install, runtime folder)
///
/// A hub started with `XDG_RUNTIME_DIR` empty records in `<state>/opi-hub/run`
#[cfg(target_os = "linux")]
fn account_install() -> (Install, PathBuf) {
    let mut install = Install::new(Hub::Real);
    let state = install.dir.path().join("state");
    let runtime = install.dir.path().join("runtime");
    for folder in [&state, &runtime] {
        opi_crash::create_private_dir(folder).unwrap();
    }
    install.vars.retain(|(name, _)| name != "OPI_HUB_DATA_DIR");
    install
        .vars
        .push(("XDG_STATE_HOME".to_owned(), state.clone().into()));
    // Hub log and its own record, for the helpers that read the data dir
    install.data = state.join("opi-hub");
    (install, runtime)
}

#[cfg(target_os = "linux")]
fn record_in(run_dir: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(run_dir.join(DISCOVERY_FILE)).ok()?).ok()
}

/// Hub started from a shell without `XDG_RUNTIME_DIR`: its pid
#[cfg(target_os = "linux")]
fn start_without_runtime(install: &Install) -> Value {
    let output = install.opi_with(&["--json", "hub", "start"], &[("XDG_RUNTIME_DIR", "")]);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let record = record_in(&install.data.join("run")).expect("record in the fallback folder");
    assert_eq!(document(&output)["result"]["pid"], record["pid"]);
    record["pid"].clone()
}

#[cfg(target_os = "linux")]
#[test]
fn status_and_stop_find_a_hub_started_without_the_runtime_folder_variable() {
    let (install, runtime) = account_install();
    let pid = start_without_runtime(&install);
    let shell = [("XDG_RUNTIME_DIR", runtime.to_str().unwrap())];

    let output = install.opi_with(&["--json", "hub", "status"], &shell);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(document(&output)["result"]["pid"], pid);

    let output = install.opi_with(&["--json", "hub", "stop"], &shell);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    assert!(record_in(&install.data.join("run")).is_none());
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "{:?}",
        install.hubs()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_forced_stop_finds_the_record_in_the_fallback_folder() {
    let (install, runtime) = account_install();
    let pid = start_without_runtime(&install);
    let shell = [("XDG_RUNTIME_DIR", runtime.to_str().unwrap())];

    let output = install.opi_with(&["--json", "hub", "stop", "--force", "--yes"], &shell);
    assert_eq!(code(&output), Some(0), "{output:?}\n{}", install.logs());
    let result = document(&output)["result"].clone();
    assert_eq!(result["forced"], true, "{result}");
    assert!(
        install.wait_for_hubs(<[u32]>::is_empty),
        "pid {pid}: {:?}",
        install.hubs()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_runtime_folder_hub_wins_when_both_answer() {
    let (install, runtime) = account_install();
    start_without_runtime(&install);
    let runtime_text = runtime.to_str().unwrap();
    // A second hub on one state folder refuses to start: give it its own
    let other_state = install.dir.path().join("other-state");
    opi_crash::create_private_dir(&other_state).unwrap();
    install.launch(
        "opi-hub",
        &[
            ("XDG_RUNTIME_DIR", runtime_text),
            ("XDG_STATE_HOME", other_state.to_str().unwrap()),
        ],
    );
    let run_dir = runtime.join("opi-hub");
    let deadline = Instant::now() + END_BOUND;
    let record = loop {
        if let Some(record) = record_in(&run_dir) {
            break record;
        }
        assert!(
            Instant::now() < deadline,
            "no record in {}",
            run_dir.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    let output = install.opi_with(
        &["--json", "hub", "status"],
        &[("XDG_RUNTIME_DIR", runtime_text)],
    );
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(document(&output)["result"]["pid"], record["pid"]);
}

/// Fake hub found by its record that speaks another Hub API
fn incompatible_hub() -> (Install, u32, String) {
    let install = Install::new(Hub::Fake("answer"));
    install.launch("opi-hub", &[("OPI_FAKE_HUB_API", "other")]);
    let record = install.wait_for_record();
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    let endpoint = record["endpoint"].as_str().unwrap().to_owned();
    (install, pid, endpoint)
}

/// The text for a recorded hub of another Hub API, word for word
fn record_form(endpoint: &str, pid: u32) -> String {
    format!(
        "the opi-hub at {endpoint} (pid {pid}) uses Hub API 9.1.0 and this opi uses {}, so no \
         command was sent. Check that opi and the opi-hub it starts (the one next to opi, else \
         the first on PATH) are from the same release, update the older one if not, and try \
         again. If this error stays, end the running hub with `opi hub stop --force`: its \
         sessions end and a flash it runs is cut.",
        opi_protocol::RPC_API_VERSION
    )
}

#[test]
fn a_recorded_hub_of_another_api_exits_3_with_its_pid_and_no_stale_record_advice() {
    let (install, pid, endpoint) = incompatible_hub();
    for command in [&["session", "list"][..], &["hub", "status"][..]] {
        let mut args = vec!["--json"];
        args.extend(command);
        let output = install.opi(&args);
        assert_eq!(code(&output), Some(3), "{command:?}: {output:?}");
        let error = document(&output)["error"].clone();
        assert_eq!(error["name"], "protocol_mismatch", "{error}");
        assert_eq!(error["message"], record_form(&endpoint, pid), "{error}");
        let human = install.opi(command);
        assert_eq!(code(&human), Some(3), "{human:?}");
        let text = String::from_utf8_lossy(&human.stderr);
        assert!(text.contains(&record_form(&endpoint, pid)), "{text}");
        for wrong in ["does not answer", "delete that file"] {
            assert!(!text.contains(wrong), "{wrong}: {text}");
        }
    }
    // Still running, its record kept
    assert_eq!(install.hubs(), [pid]);
    assert!(install.record().is_some());
}

#[test]
fn hub_start_over_a_recorded_hub_of_another_api_starts_none_and_says_why() {
    let (install, pid, endpoint) = incompatible_hub();
    let output = install.opi(&["--json", "hub", "start"]);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "protocol_mismatch", "{error}");
    assert_eq!(error["message"], record_form(&endpoint, pid), "{error}");
    assert_eq!(install.hubs(), [pid], "{}", install.logs());
}

#[test]
fn force_without_a_yes_asks_about_a_hub_of_another_api_and_ends_nothing() {
    let (install, pid, endpoint) = incompatible_hub();
    let output = install.opi(&["--json", "hub", "stop", "--force"]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(error_name(&output), "confirmation_needed");
    let text = format!("{output:?}");
    let asked = format!("opi-hub pid {pid} speaks another Hub API at {endpoint}.");
    assert!(text.contains(&asked), "{text}");
    assert!(!text.contains("does not answer"), "{text}");
    assert_eq!(install.hubs(), [pid]);
    assert!(install.record().is_some());
}

#[test]
fn force_with_a_yes_ends_a_hub_of_another_api_and_says_it_spoke_another_api() {
    let (install, pid, endpoint) = incompatible_hub();
    let output = install.opi(&["hub", "stop", "--force", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!(
            "ended opi-hub pid {pid} (it spoke another Hub API at {endpoint})"
        )),
        "{stdout}"
    );
    assert!(!stdout.contains("did not answer"), "{stdout}");
    assert!(install.hubs().is_empty());
    assert!(install.record().is_none());
}

#[test]
fn force_refuses_a_hub_of_another_api_whose_start_time_is_off_record_and_names_its_endpoint() {
    // Answers with another Hub API, start time 1 h off its record
    let install = Install::new(Hub::Fake("answer"));
    install.launch(
        "opi-hub",
        &[
            ("OPI_FAKE_HUB_API", "other"),
            ("OPI_FAKE_HUB_SKEW_MS", "3600000"),
        ],
    );
    let record = install.wait_for_record();
    let endpoint = record["endpoint"].as_str().unwrap();
    let pid = record["pid"].as_u64().unwrap();
    let recorded = record["started_at_ms"].as_u64().unwrap();
    let head = format!("pid {pid} started at ");
    // Whole message after the OS start time, so a doubled phrase fails
    let tail = format!(
        " ms, but the record says {recorded} ms; nothing was ended. End the opi-hub of \
         another Hub API that answers at {endpoint} by hand."
    );
    // Refused before the question
    let output = install.opi(&["--json", "hub", "stop", "--force"]);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "not_the_hub", "{error}");
    let message = error["message"].as_str().unwrap();
    let started = message
        .strip_prefix(&head)
        .and_then(|rest| rest.strip_suffix(&tail))
        .unwrap_or_else(|| panic!("{message}"));
    assert!(
        !started.is_empty() && started.bytes().all(|b| b.is_ascii_digit()),
        "{message}"
    );
    assert_eq!(install.hubs().len(), 1, "nothing was ended");
    assert!(install.record().is_some());
}

/// Above every Linux pid, and no multiple of 4 as every Windows pid is
const NO_PID: u32 = 0x7fff_fff3;

#[test]
fn force_leaves_the_files_of_a_hub_of_another_api_whose_pid_is_not_visible() {
    let (install, pid, endpoint) = incompatible_hub();
    let mut record = install.record().unwrap();
    record["pid"] = Value::from(NO_PID);
    std::fs::write(install.data.join(DISCOVERY_FILE), record.to_string()).unwrap();
    let token = install.data.join(opi_protocol::OPERATOR_TOKEN_FILE);
    std::fs::write(&token, "of the running hub").unwrap();

    let output = install.opi(&["--json", "hub", "stop", "--force", "--yes"]);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "not_the_hub", "{error}");
    assert_eq!(
        error["message"],
        format!(
            "pid {NO_PID} is not visible here; nothing was ended. End the opi-hub of another \
             Hub API that answers at {endpoint} by hand."
        ),
        "{error}"
    );
    assert_eq!(install.record(), Some(record));
    assert!(install.data.join(HUB_LOCK_FILE).exists());
    assert!(token.exists());
    // Still answers
    assert_eq!(install.hubs(), [pid]);
    let status = install.opi(&["--json", "hub", "status"]);
    assert_eq!(error_name(&status), "protocol_mismatch");
}

/// What `opi doctor` prints for a hub of another Hub API, before the error line
const DOCTOR_PROTOCOL_MISMATCH: &str = "OPI setup: no working opi-hub (protocol_mismatch)\n\
     Fix: fix the error below, then retry.\nRetry: opi doctor\n";

#[cfg(target_os = "linux")]
#[test]
fn a_hub_of_another_api_in_the_fallback_folder_is_named_and_no_hub_is_started() {
    let mut install = Install::new(Hub::Fake("answer"));
    let state = install.dir.path().join("state");
    let runtime = install.dir.path().join("runtime");
    for folder in [&state, &runtime] {
        opi_crash::create_private_dir(folder).unwrap();
    }
    install.vars.retain(|(name, _)| name != "OPI_HUB_DATA_DIR");
    install
        .vars
        .push(("XDG_STATE_HOME".to_owned(), state.clone().into()));
    // The fake hub records in the folder a hub started without `XDG_RUNTIME_DIR` uses
    let fallback = state.join("opi-hub").join("run");
    install.launch(
        "opi-hub",
        &[
            ("OPI_HUB_DATA_DIR", fallback.to_str().unwrap()),
            ("OPI_FAKE_HUB_API", "other"),
        ],
    );
    let deadline = Instant::now() + END_BOUND;
    let record = loop {
        if let Some(record) = record_in(&fallback) {
            break record;
        }
        assert!(
            Instant::now() < deadline,
            "no record in the fallback folder"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
    let endpoint = record["endpoint"].as_str().unwrap().to_owned();
    let shell = [("XDG_RUNTIME_DIR", runtime.to_str().unwrap())];
    for command in [&["session", "list"][..], &["hub", "start"][..]] {
        let mut args = vec!["--json"];
        args.extend(command);
        let output = install.opi_with(&args, &shell);
        assert_eq!(code(&output), Some(3), "{command:?}: {output:?}");
        let error = document(&output)["error"].clone();
        assert_eq!(error["name"], "protocol_mismatch", "{error}");
        assert_eq!(error["message"], record_form(&endpoint, pid), "{error}");
    }
    assert!(
        record_in(&runtime.join("opi-hub")).is_none(),
        "no second hub"
    );
    assert_eq!(install.hubs(), [pid]);
}

#[test]
fn doctor_against_a_recorded_hub_of_another_api_says_to_fix_the_error_below() {
    let (install, pid, endpoint) = incompatible_hub();
    let output = install.opi(&["doctor"]);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(DOCTOR_PROTOCOL_MISMATCH), "{stdout}");
    for wrong in ["Hub log", "Hub output log", "runs and answers"] {
        assert!(!stdout.contains(wrong), "{wrong}: {stdout}");
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&record_form(&endpoint, pid)), "{stderr}");
    assert_eq!(install.hubs(), [pid]);
}

/// OS error of a loopback connect to a port that does not listen
#[cfg(windows)]
const REFUSED: i32 = 10061;
#[cfg(not(windows))]
const REFUSED: i32 = 111;

/// `opi --json session list` against a data root whose record names url
///
/// The record has no live pid and the run folder a key, so the dial reaches url
fn session_list_against(url: &str) -> (Output, String) {
    let data = common::temp_dir();
    let _key = run_folder_key(data.path());
    common::publish::publish(data.path(), NO_PID, 1, url);
    let output = common::opi(
        &["--json", "session", "list"],
        &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
    );
    let discovery = data.path().join(DISCOVERY_FILE).display().to_string();
    (output, discovery)
}

/// The not-answering text of a record with its reason
fn not_answering_text(discovery: &str, url: &str, why: &str) -> String {
    format!(
        "opi-hub in {discovery} (pid {NO_PID}) does not answer at {url}: {why}; run the command \
         again, and if it keeps failing, `opi hub stop --force` ends it, with its sessions and any \
         running flash"
    )
}

#[test]
fn a_recorded_hub_that_is_gone_shows_the_os_error_of_the_refused_connect() {
    let url = dead_wss_url();
    let (output, discovery) = session_list_against(&url);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_unreachable", "{error}");
    // The refusal the OS gave, as std prints it
    let why = format!("transport: {}", std::io::Error::from_raw_os_error(REFUSED));
    assert_eq!(
        error["message"],
        not_answering_text(&discovery, &url, &why),
        "{error}"
    );
}

#[test]
fn a_recorded_hub_that_takes_tcp_but_no_tls_shows_the_bound_that_ended() {
    // Bound, never accepted, TCP connects without TLS handshake
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = wss_url(listener.local_addr().unwrap());
    let started = Instant::now();
    let (output, discovery) = session_list_against(&url);
    let took = started.elapsed();
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_unreachable", "{error}");
    // The bound ended before TLS: the cause alone, no advice inside it
    let why = format!(
        "no secure connection: {}",
        std::io::Error::from(std::io::ErrorKind::TimedOut)
    );
    assert_eq!(
        error["message"],
        not_answering_text(&discovery, &url, &why),
        "{error}"
    );
    assert!(
        took < CONNECT_BOUND + Duration::from_secs(5),
        "took {took:?}"
    );
    drop(listener);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_hub_whose_status_call_fails_names_that_call_and_its_error() {
    // Takes the dial and the negotiate, then answers hub.status with an error
    let refusal = "status is not served by this stand-in";
    let failed = serde_json::json!({"error": {"code": -32603, "message": refusal}});
    let url = common::hub::fake_hub(common::hub::accepted(), vec![("hub.status", failed)]).await;
    let data = common::temp_dir();
    let _key = run_folder_key(data.path());
    // The run folder's key names the stand-in, so the pinned dial reaches it
    let key_file = common::hub_paths(data.path()).run_dir.join(ACCESS_KEY_FILE);
    let stand_in_key = common::hub::key_file_of(&url).unwrap();
    common::hub::swap_key_cert(&key_file, &common::hub::key_cert(&stand_in_key));
    common::publish::publish(data.path(), NO_PID, 1, &url);
    let output = common::hub::opi_off_runtime(
        &["--json", "session", "list"],
        &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
    )
    .await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_unreachable", "{error}");
    let discovery = data.path().join(DISCOVERY_FILE).display().to_string();
    let call = "hub.status failed: ";
    let whole = not_answering_text(&discovery, &url, call);
    let (head, tail) = whole.split_once(call).unwrap();
    let message = error["message"].as_str().unwrap();
    assert!(message.starts_with(&format!("{head}{call}")), "{message}");
    assert!(message.contains(refusal), "{message}");
    assert!(message.ends_with(tail), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_hub_that_fails_the_tls_handshake_shows_that_error() {
    // Reads the TLS hello, then closes: the handshake fails, no bound ends
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = wss_url(listener.local_addr().unwrap());
    let closer = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut [0u8; 4096]).await;
        }
    });
    let data = common::temp_dir();
    let _key = run_folder_key(data.path());
    common::publish::publish(data.path(), NO_PID, 1, &url);
    // The library's own error for this listener, as answering gets it
    let run_dir = common::hub_paths(data.path()).run_dir;
    let source =
        match opi_client::connect_pinned(&url, &run_dir, opi_client::Options::default()).await {
            Err(opi_client::ClientError::Access(opi_client::AccessError::NoSecureConnection {
                source,
                ..
            })) => source,
            other => panic!("{:?}", other.err()),
        };
    // A source whose text is more than its kind, so the cause is told apart
    assert_ne!(source.to_string(), source.kind().to_string());
    let output = common::hub::opi_off_runtime(
        &["--json", "session", "list"],
        &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
    )
    .await;
    closer.abort();
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_unreachable", "{error}");
    let discovery = data.path().join(DISCOVERY_FILE).display().to_string();
    let why = format!("no secure connection: {source}");
    assert_eq!(
        error["message"],
        not_answering_text(&discovery, &url, &why),
        "{error}"
    );
}
