//! Contract baseline of opi-cli
//!
//! Result shape of each command path with --json
//! Name and exit of each own failure
//! Environment names opi-cli reads

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Child, Output};

use common::golden::{crate_root, golden_text};
use common::hub::{
    FLASH, RAM, SCENARIO_CHIP, STUB_SESSION, TARGET, UNKNOWN_OUTCOME, accepted, binary_frame_hub,
    client, closing_hub, code, control_answers, control_granted, fake_hub, flash_answer, hub,
    hub_with, image, key_cert, one_probe, opi_at, opted_in_hub, other_version, own_key_copy, owned,
    pin_text, recording_hub, released_halted, rtt_hub, rtt_subscribed, run_folder_key,
    scripted_hub, session_answers, stopping_rtt_hub, stub_status, unanswered, unknown_session,
    unowned_session, url_of,
};
use common::release::{INSTALLS, NEWER, Site, ends};
use common::stall::unix_ms;
use common::{
    CLOSED, CLOSED_URL, CONTROL_BLOCK, Running, command, data_with_session_file,
    diagnostics_create, elf_with, example, golden, last_document, opi, opi_command, output_within,
    paths_under, shape, temp_dir, type_name,
};
use opi_cli::commands::command_paths;
use opi_crash::private::{FolderKind, PrivateFolder};
use opi_protocol::{DISCOVERY_FILE, DiscoveryRecord, RPC_API_VERSION};
use opi_symbols::test_elf::TestElf;
use serde_json::{Value, json};

/// Result shape of every command path
const RESULTS: &str = "tests/golden/results.json";
/// Name, exit and category of every own failure
const ERRORS: &str = "tests/golden/errors.json";
/// Environment and file names opi-cli reads, each with its proof
const ENVIRONMENT: &str = "tests/golden/environment.json";
/// Schema identifier of every document
const SCHEMA: &str = "opi-cli/1";
/// `SYS_EXIT` reason `ADP_Stopped_ApplicationExit`, the only one the hub sends with an exit status
const ADP_STOPPED_APPLICATION_EXIT: u32 = 0x20026;
/// Session id no opi-hub opened
const UNKNOWN_SESSION: &str = "sess-ffffffffffffffffffffffffffffffff";

/// Successful --json runs of each command path, by path
#[derive(Default)]
struct Results(BTreeMap<String, Recorded>);

#[derive(Default)]
struct Recorded {
    cases: Vec<String>,
    documents: Vec<Value>,
    /// JSON Lines before the final document, by line kind
    lines: BTreeMap<String, Vec<Value>>,
}

impl Results {
    fn record(&mut self, path: &str, case: &str, output: &Output) {
        let text = String::from_utf8(output.stdout.clone()).unwrap();
        self.record_text(path, case, code(output), &text, &format!("{output:?}"));
    }

    /// Record one exit 0 run: line kinds, then final document
    fn record_text(&mut self, path: &str, case: &str, exit: Option<i32>, text: &str, run: &str) {
        assert_eq!(exit, Some(0), "{path} ({case}): {run}");
        let mut lines: Vec<Value> = text
            .lines()
            .map(|line| {
                serde_json::from_str(line).unwrap_or_else(|_| {
                    panic!("{path} ({case}) printed a line that is not JSON: {line}")
                })
            })
            .collect();
        let document = lines
            .pop()
            .unwrap_or_else(|| panic!("{path} ({case}) printed nothing: {run}"));
        assert_eq!(document["schema"], SCHEMA, "{path} ({case}): {document}");
        assert_eq!(document["ok"], true, "{path} ({case}): {document}");
        let recorded = self.0.entry(path.to_owned()).or_default();
        recorded.cases.push(case.to_owned());
        recorded.documents.push(document);
        for line in lines {
            recorded
                .lines
                .entry(line_kind(&line))
                .or_default()
                .push(line);
        }
    }

    fn text(&self) -> String {
        let mut paths = serde_json::Map::new();
        for (path, recorded) in &self.0 {
            let mut entry = json!({
                "cases": recorded.cases,
                "document": shape(&recorded.documents),
            });
            if !recorded.lines.is_empty() {
                let lines: serde_json::Map<String, Value> = recorded
                    .lines
                    .iter()
                    .map(|(kind, lines)| (kind.clone(), shape(lines)))
                    .collect();
                entry["lines"] = Value::Object(lines);
            }
            paths.insert(path.clone(), entry);
        }
        format!("{}\n", serde_json::to_string_pretty(&paths).unwrap())
    }
}

/// Kind of a JSON Line: its method, else its member names
fn line_kind(line: &Value) -> String {
    if let Some(method) = line["method"].as_str() {
        return method.to_owned();
    }
    let names: Vec<&str> = line
        .as_object()
        .map(|members| members.keys().map(String::as_str).collect())
        .unwrap_or_default();
    format!("{{{}}}", names.join(","))
}

/// Own failures by name: category by value, prose by type
#[derive(Default)]
struct Failures(BTreeMap<String, Value>);

impl Failures {
    fn record(&mut self, name: &str, case: &str, output: &Output) {
        self.record_document(name, case, code(output), &last_document(output));
    }

    /// Record the own failure a run ended with
    fn record_document(&mut self, name: &str, case: &str, exit: Option<i32>, document: &Value) {
        assert_eq!(document["ok"], false, "{name}: {document}");
        let error = &document["error"];
        assert_eq!(error["name"], name, "{case}: {document}");
        assert_eq!(
            error["code"],
            Value::Null,
            "{name} is not an own failure: {document}"
        );
        let entry = json!({
            "case": case,
            "exit": exit,
            "code": error["code"],
            "reason": error["reason"],
            "action": error["action"],
            "target_state_uncertain": error["target_state_uncertain"],
            "message": type_name(&error["message"]),
            "detail": type_name(&error["detail"]),
            "data": type_name(&error["data"]),
        });
        assert!(
            self.0.insert(name.to_owned(), entry).is_none(),
            "{name} recorded twice"
        );
    }

    /// A name no run here makes, with why and its pinning test, if any
    fn unreached(&mut self, name: &str, why: &str, pinned_by: Option<&str>) {
        let mut entry = json!({ "unreached": why });
        if let Some(test) = pinned_by {
            entry["pinned_by"] = json!(test);
        }
        assert!(
            self.0.insert(name.to_owned(), entry).is_none(),
            "{name} recorded twice"
        );
    }

    fn text(&self) -> String {
        format!("{}\n", serde_json::to_string_pretty(&self.0).unwrap())
    }
}

/// opi-cli run with no hub that can answer or be started
fn offline(words: &[&str]) -> Output {
    opi(words, &CLOSED)
}

/// Process that is not opi-hub, ended on drop
struct NotAHub(Child);

impl Drop for NotAHub {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Every command path with --json, recorded as shapes
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_command_path_prints_the_result_shape_of_the_golden() {
    let mut results = Results::default();
    let dir = temp_dir();
    on_one_scripted_session(&mut results, dir.path()).await;
    on_other_hubs(&mut results).await;
    with_no_hub(&mut results, dir.path());
    hub_keys(&mut results).await;
    golden(RESULTS, &results.text());
}

/// Halt wait on a core that halts well within its bound
const WAIT_HALTED: &[&str] = &["debug", "wait-halted", "--timeout-ms", "10000"];

const STOP_REASON: &[&str] = &["debug", "stop-reason"];
const RESET_HALT: &[&str] = &["debug", "reset-halt"];

/// One scripted session: each command, then a watch and stop
async fn on_one_scripted_session(results: &mut Results, dir: &Path) {
    let image = image(dir);
    let image = image.to_str().unwrap();
    // The scripted worker checks the magic only
    let elf = dir.join("stack.elf");
    std::fs::write(&elf, b"\x7fELF\x01\x01\x01\x00").unwrap();
    let elf = elf.to_str().unwrap();
    let scripted = hub(&["success"]).await;
    let url = url_of(&scripted);
    let on_session = "scripted worker, success scenario, one session attached";
    for (path, case, words) in [
        (
            "opi hub status",
            "scripted worker, no session",
            &["hub", "status"][..],
        ),
        ("opi doctor", "scripted worker, no session", &["doctor"][..]),
        (
            "opi probe list",
            "scripted worker, one probe",
            &["probe", "list"][..],
        ),
        (
            "opi probe vtref",
            "scripted probe, not measured",
            &["probe", "vtref"][..],
        ),
        ("opi target list", "pinned catalog", &["target", "list"][..]),
        (
            "opi target search",
            "pinned catalog",
            &["target", "search", "F072"][..],
        ),
        (
            "opi target resolve",
            "scripted probe",
            &["target", "resolve"][..],
        ),
        (
            "opi session attach",
            "scripted probe, target named",
            &["session", "attach", "--target", TARGET][..],
        ),
        ("opi session list", on_session, &["session", "list"][..]),
        ("opi session status", on_session, &["session", "status"][..]),
        (
            "opi session capabilities",
            on_session,
            &["session", "capabilities"][..],
        ),
        ("opi debug halt", on_session, &["debug", "halt"][..]),
        ("opi debug stop-reason", on_session, STOP_REASON),
        ("opi debug wait-halted", on_session, WAIT_HALTED),
        ("opi debug step", on_session, &["debug", "step"][..]),
        ("opi stack", on_session, &["stack", "--elf", elf][..]),
        ("opi reg list", on_session, &["reg", "list"][..]),
        ("opi reg read", on_session, &["reg", "read", "pc"][..]),
        (
            "opi reg write",
            on_session,
            &["reg", "write", "pc", "0x08000100"][..],
        ),
        (
            "opi mem write",
            on_session,
            &["mem", "write", RAM, "11223344"][..],
        ),
        ("opi mem read", on_session, &["mem", "read", RAM, "4"][..]),
        (
            "opi flash program",
            on_session,
            &["flash", "program", image, "--base-address", FLASH][..],
        ),
        (
            "opi flash verify",
            on_session,
            &["flash", "verify", image, "--base-address", FLASH][..],
        ),
        (
            "opi flash erase",
            on_session,
            &["flash", "erase", "--yes"][..],
        ),
        ("opi debug reset-halt", on_session, RESET_HALT),
        ("opi debug reset", on_session, &["debug", "reset"][..]),
        ("opi debug run", on_session, &["debug", "run"][..]),
        ("opi gdb", on_session, &["gdb"][..]),
        (
            "opi hub start",
            "--hub names a running Hub",
            &["hub", "start"][..],
        ),
    ] {
        let args = [&["--json"][..], words].concat();
        results.record(path, case, &opi_at(&url, &args).await);
    }
    watch_then_stop(results, scripted).await;
}

/// Watch the one session from a halt to its close, then stop the hub
async fn watch_then_stop(results: &mut Results, scripted: opi_hub::HubServerTask) {
    let url = url_of(&scripted);
    let observer = client(&url, "baseline").await;
    let sessions = observer
        .call::<opi_protocol::SessionList>(())
        .await
        .unwrap()
        .sessions;
    let id = sessions[0].session_id;
    let mut watch = Running::start(
        &url,
        &["--json", "session", "watch", "--session", &id.to_string()],
    );
    watch.until("session_id");
    let output = opi_at(&url, &["--json", "debug", "halt"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    watch.until("session.operation");
    // Scripted detach: target state uncertain, session closes
    let _ = observer.session(id).detach().await;
    let (exit, text) = watch.ended().await;
    results.record_text(
        "opi session watch",
        "one session halted, then detached",
        exit,
        &text,
        &text,
    );
    observer.close().await;

    // After the detach its snapshot lists no session
    let mut watch = Running::start(&url, &["--json", "session", "watch"]);
    watch.until("snapshot");
    let output = opi_at(&url, &["--json", "hub", "stop", "--yes"]).await;
    results.record(
        "opi hub stop",
        "--hub names a running Hub, no session",
        &output,
    );
    // In-process hub only records the stop, so end it here
    scripted.shutdown().await;
    let (exit, text) = watch.ended().await;
    results.record_text(
        "opi session watch",
        "the Hub stops while it watches",
        exit,
        &text,
        &text,
    );
}

/// Detach, points, force and RTT, each on the hub it needs
async fn on_other_hubs(results: &mut Results) {
    // Detach whose target state is known, from a fake hub
    let answer = json!({"result": released_halted()});
    let url = fake_hub(accepted(), vec![("session.detach", answer)]).await;
    let output = opi_at(&url, &["--json", "session", "detach"]).await;
    results.record("opi session detach", "fake Hub, released halted", &output);

    // Semihosting whose read answers with the firmware's success exit (no reason) and no text
    let exit = json!({"success": true});
    let url = fake_hub(
        accepted(),
        vec![(
            "semihosting.read",
            json!({"result": {"text": "", "stream": "stdout", "next": 0, "lost": 0,
                "unsupported": 0, "stopped": "idle", "exit": exit}}),
        )],
    )
    .await;
    let output = opi_at(&url, &["--json", "semihosting", "--session", STUB_SESSION]).await;
    results.record(
        "opi semihosting",
        "fake Hub, the firmware exits with success",
        &output,
    );

    // Breakpoints and watchpoints on their scripted scenarios
    for (scenario, steps) in [
        (
            "pinned-breakpoints",
            [("opi bp set", "bp", "set"), ("opi bp clear", "bp", "clear")],
        ),
        (
            "pinned-comparators",
            [("opi wp set", "wp", "set"), ("opi wp clear", "wp", "clear")],
        ),
    ] {
        let points = hub(&[scenario]).await;
        let url = url_of(&points);
        unowned_session(&url, TARGET, None, true).await;
        for (path, noun, verb) in steps {
            let address = if noun == "bp" { "0x08000100" } else { RAM };
            let mut args = vec!["--json", noun, verb, address];
            if noun == "wp" && verb == "set" {
                args.extend(["--access", "write"]);
            }
            let output = opi_at(&url, &args).await;
            results.record(
                path,
                &format!("scripted worker, {scenario} scenario"),
                &output,
            );
        }
        points.shutdown().await;
    }

    // Force from another client on an opted-in opi-hub
    let opted = opted_in_hub(&["success"]).await;
    let url = url_of(&opted);
    let holder = client(&url, "holder").await;
    holder
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    let output = opi_at(
        &url,
        &[
            "--json", "control", "force", "--reason", "baseline", "--yes",
        ],
    )
    .await;
    results.record("opi control force", "another client holds control", &output);
    holder.close().await;
    opted.shutdown().await;

    // RTT text until its session closes
    let (rtt, url) = rtt_hub().await;
    let (owner, id) = owned(&url).await;
    let mut reading = Running::start(
        &url,
        &[
            "--json",
            "rtt",
            "--session",
            &id.to_string(),
            "--from",
            "oldest",
        ],
    );
    reading.until("tick 2");
    owner.session(id).detach().await.unwrap();
    let (exit, text) = reading.ended().await;
    results.record_text(
        "opi rtt",
        "scripted RTT text, then the session closes",
        exit,
        &text,
        &text,
    );
    owner.close().await;
    rtt.shutdown().await;
    rtt_ends(results).await;
}

/// RTT runs ended by a hub stop and with a refused input write
async fn rtt_ends(results: &mut Results) {
    let (url, _) = stopping_rtt_hub().await;
    let reading = Running::start(
        &url,
        &[
            "--json",
            "rtt",
            "--session",
            STUB_SESSION,
            "--from",
            "oldest",
        ],
    );
    let (exit, text) = reading.ended().await;
    results.record_text("opi rtt", "a Hub stop cuts a read", exit, &text, &text);

    // Write refused as unknown method, one slow read, then the end
    let mut answers = vec![
        ("rtt.subscribe", rtt_subscribed()),
        ("rtt.read", unanswered()),
        ("rtt.read", unknown_session()),
    ];
    answers.extend(control_answers());
    let url = scripted_hub(true, answers).await;
    let dir = temp_dir();
    let input = dir.path().join("input");
    std::fs::write(&input, "ping\n").unwrap();
    let words = [
        "--hub",
        &url,
        "--json",
        "rtt",
        "--session",
        STUB_SESSION,
        "--from",
        "oldest",
        "--input",
    ];
    let (mut command, _data) = opi_command(&words);
    command.stdin(std::fs::File::open(&input).unwrap());
    let child = command.spawn().unwrap();
    let output = tokio::task::block_in_place(|| output_within(child, Path::new("opi"), &words));
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    results.record_text(
        "opi rtt",
        "a refused write stops the input, then the session closes",
        output.status.code(),
        &text,
        &text,
    );
}

/// The hub key verbs: trust needs a hub, rotate a stopped one
async fn hub_keys(results: &mut Results) {
    let scripted = hub(&["success"]).await;
    let url = url_of(&scripted);
    let (keys, state) = (temp_dir(), temp_dir());
    // A copy the test owns, as a user makes one from the hub host
    let key_file = own_key_copy(&url, keys.path());
    let pin = pin_text(&key_cert(&key_file));
    let words = [
        "--json",
        "--hub",
        &url,
        "hub",
        "trust",
        "--fingerprint",
        &pin,
    ];
    let vars = [
        ("OPI_HUB_KEY_FILE", key_file.to_str().unwrap()),
        ("XDG_STATE_HOME", state.path().to_str().unwrap()),
        ("LOCALAPPDATA", state.path().to_str().unwrap()),
    ];
    // Off the runtime thread, so the hub keeps serving
    let output = tokio::task::block_in_place(|| opi(&words, &vars));
    results.record("opi hub trust", "the Hub's own fingerprint", &output);
    scripted.shutdown().await;
    let data = temp_dir();
    let output = opi(
        &["--json", "hub", "identity", "rotate"],
        &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
    );
    results.record("opi hub identity rotate", "no Hub running", &output);
}

/// Commands that need no hub
fn with_no_hub(results: &mut Results, dir: &Path) {
    let elf = elf_with(dir, "rtt.elf", &[CONTROL_BLOCK]);
    let data = data_with_session_file();
    let report = dir.join("report.json");
    for (path, case, words) in [
        (
            "opi log show",
            "saved session file",
            &["log", "show", "tests/fixtures/log-show-saved-lines.jsonl"][..],
        ),
        (
            "opi sym find",
            "ELF with one symbol",
            &["sym", "find", &elf, CONTROL_BLOCK][..],
        ),
        ("opi commands", "the command tree", &["commands"][..]),
        ("opi completions", "bash", &["completions", "bash"][..]),
    ] {
        let mut args = vec!["--json"];
        args.extend_from_slice(words);
        results.record(path, case, &offline(&args));
    }
    let output = diagnostics_create(data.path(), &report, &["--json", "--yes"]);
    results.record("opi diagnostics create", "one saved session file", &output);
    let site = Site::new(NEWER, INSTALLS);
    let output = site.opi(&["--json", "update", "--check"]);
    results.record("opi update", "a newer release, --check", &output);
}

/// Every own failure name: a run making it, else why none here does
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_own_failure_gives_the_name_exit_and_category_of_the_golden() {
    let mut failures = Failures::default();
    let dir = temp_dir();
    let image = image(dir.path());
    let image = image.to_str().unwrap();
    finding_a_hub(&mut failures);
    on_scripted_hubs(&mut failures, image).await;
    on_fake_hubs(&mut failures, image).await;
    with_files_and_flags(&mut failures, dir.path());
    updating(&mut failures);
    unreached(&mut failures);
    golden(ERRORS, &failures.text());
}

/// hub status at the closed URL, a run folder key to reach the port
fn closed_hub_status() -> Output {
    let data = temp_dir();
    let _key = common::hub::run_folder_key(data.path());
    opi(
        &["--json", "--hub", CLOSED_URL, "hub", "status"],
        &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
    )
}

/// Finding, starting and force-ending a hub
fn finding_a_hub(failures: &mut Failures) {
    failures.record(
        "hub_not_running",
        "hub status, no Hub running",
        &opi(&["--json", "hub", "status"], &[]),
    );
    failures.record(
        "hub_unreachable",
        "--hub names a port nothing listens on",
        &closed_hub_status(),
    );
    failures.record(
        "hub_program_not_found",
        "probe list, no opi-hub to start",
        &opi(&["--json", "probe", "list"], &[]),
    );
    let not_runnable = temp_dir();
    std::fs::write(
        not_runnable
            .path()
            .join(format!("opi-hub{}", std::env::consts::EXE_SUFFIX)),
        "not a program",
    )
    .unwrap();
    let data = temp_dir();
    failures.record(
        "hub_start_failed",
        "probe list, the opi-hub on the search path is not a program",
        &opi(
            &["--json", "probe", "list"],
            &[
                ("OPI_HUB_DATA_DIR", data.path().to_str().unwrap()),
                ("PATH", not_runnable.path().to_str().unwrap()),
            ],
        ),
    );
    let program = Path::new(env!("CARGO_BIN_EXE_opi"));
    let child = command(program, &["--json", "hub", "status"], &[])
        .env_remove("OPI_HUB_DATA_DIR")
        .env_remove("HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("LOCALAPPDATA")
        .spawn()
        .unwrap();
    failures.record(
        "no_user_directory",
        "hub status with no data dir and no home or state folder variable",
        &output_within(child, program, &["--json", "hub", "status"]),
    );
    let data = temp_dir();
    // A key in the run folder, so the dial reaches the closed port
    let _key = run_folder_key(data.path());
    let own = temp_dir();
    let vars = [
        ("OPI_HUB_DATA_DIR".to_owned(), own.path().into()),
        ("OPI_FAKE_HUB".to_owned(), "silent".into()),
    ];
    let other = NotAHub(command(&example("fake_hub"), &[], &vars).spawn().unwrap());
    let record = DiscoveryRecord {
        pid: other.0.id(),
        endpoint: CLOSED_URL.to_owned(),
        api_version: RPC_API_VERSION.to_owned(),
        started_at_ms: unix_ms(),
    };
    std::fs::write(
        data.path().join(DISCOVERY_FILE),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    failures.record(
        "not_the_hub",
        "hub stop --force, the recorded pid is a running program, not opi-hub",
        &opi(
            &["--json", "hub", "stop", "--force", "--yes"],
            &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
        ),
    );
    let data = temp_dir();
    let state = PrivateFolder::check(data.path(), FolderKind::State).unwrap();
    // The state lock a running hub holds
    let _held = opi_identity::lock_state(&state).unwrap().unwrap();
    failures.record(
        "hub_running",
        "hub identity rotate while a Hub holds the state lock",
        &opi(
            &["--json", "hub", "identity", "rotate"],
            &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
        ),
    );
}

/// Scripted Hubs: held session, none, verify failure, two probes
async fn on_scripted_hubs(failures: &mut Failures, image: &str) {
    let scripted = hub(&["success"]).await;
    let url = url_of(&scripted);
    let holder = client(&url, "holder").await;
    holder
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();
    for (name, case, words) in [
        (
            "confirmation_needed",
            "hub stop with a session open, no terminal and no --yes",
            &["hub", "stop"][..],
        ),
        (
            "unknown_probe",
            "session attach --probe no listed probe matches",
            &["session", "attach", "--probe", "nosuch", "--target", TARGET][..],
        ),
        (
            "unknown_session",
            "session watch --session that is not open",
            &["session", "watch", "--session", UNKNOWN_SESSION][..],
        ),
        (
            "session_controlled",
            "gdb while another client holds control",
            &["gdb"][..],
        ),
    ] {
        let mut args = vec!["--json"];
        args.extend_from_slice(words);
        failures.record(name, case, &opi_at(&url, &args).await);
    }
    scripted.shutdown().await;
    holder.close().await;

    // On a scripted hub with no session
    let empty = hub(&["success"]).await;
    let url = url_of(&empty);
    failures.record(
        "session_needed",
        "session status with no session open",
        &opi_at(&url, &["--json", "session", "status"]).await,
    );
    unowned_session(&url, TARGET, None, true).await;
    let output = opi_at(&url, &["--json", "session", "detach"]).await;
    failures.record(
        "target_state_uncertain",
        "scripted detach, its release unobserved",
        &output,
    );
    empty.shutdown().await;
    on_verify_and_two_probe_hubs(failures, image).await;
}

/// The verify-failed scenario, and the worker that lists two probes
async fn on_verify_and_two_probe_hubs(failures: &mut Failures, image: &str) {
    let verify = hub(&["verify-failed-on-program"]).await;
    let url = url_of(&verify);
    unowned_session(&url, SCENARIO_CHIP, None, true).await;
    failures.record(
        "verify_failed",
        "flash program on the verify-failed scenario",
        &opi_at(
            &url,
            &[
                "--json",
                "flash",
                "program",
                image,
                "--base-address",
                FLASH,
                "--yes",
            ],
        )
        .await,
    );
    verify.shutdown().await;

    let two = hub_with(example("two_probe_worker"), &["success"]).await;
    let url = url_of(&two);
    for (name, case, words) in [
        (
            "probe_needed",
            "session attach, two probes and no --probe",
            &["session", "attach", "--target", TARGET][..],
        ),
        (
            "ambiguous_probe",
            "session attach --probe a kind both probes have",
            &[
                "session",
                "attach",
                "--probe",
                "cmsis_dap",
                "--target",
                TARGET,
            ][..],
        ),
    ] {
        let mut args = vec!["--json"];
        args.extend_from_slice(words);
        failures.record(name, case, &opi_at(&url, &args).await);
    }
    two.shutdown().await;
}

/// Fake and stub Hubs that answer, drop or close as each case needs
async fn on_fake_hubs(failures: &mut Failures, image: &str) {
    let url = fake_hub(
        accepted(),
        vec![("probe.list", json!({"result": {"probes": []}}))],
    )
    .await;
    failures.record(
        "no_probe",
        "session attach, the Hub lists no probe",
        &opi_at(&url, &["--json", "session", "attach"]).await,
    );
    let status = json!({"result": stub_status("halted", &Value::Null)});
    let url = fake_hub(accepted(), vec![("session.status", status)]).await;
    let program = [
        "--json",
        "flash",
        "program",
        image,
        "--base-address",
        FLASH,
        "--yes",
    ];
    failures.record(
        "no_target",
        "flash program on a session with no identified target",
        &opi_at(&url, &program).await,
    );
    let status = stub_status("halted", &Value::Null);
    let url = fake_hub(
        accepted(),
        vec![
            ("probe.list", one_probe()),
            (
                "session.attach",
                json!({"result": {"operation_id": 1, "status": status}}),
            ),
            ("gdb.info", json!({"result": {"enabled": false}})),
            ("session.status", json!({"result": status})),
        ],
    )
    .await;
    failures.record(
        "no_gdb_door",
        "gdb on a session with no GDB door",
        &opi_at(&url, &["--json", "gdb"]).await,
    );
    let url = fake_hub(
        accepted(),
        vec![(
            "session.detach",
            json!({"result": {"ok": true, "outcome": 7}}),
        )],
    )
    .await;
    failures.record(
        "bad_result",
        "session detach, the result does not read",
        &opi_at(&url, &["--json", "session", "detach"]).await,
    );
    let url = fake_hub(other_version(), Vec::new()).await;
    failures.record(
        "protocol_mismatch",
        "session list, the Hub speaks another API version",
        &opi_at(&url, &["--json", "session", "list"]).await,
    );
    let (url, _) = recording_hub(
        true,
        vec![
            (
                "session.list",
                json!({"result": {"sessions": [stub_status("halted", &Value::Null)]}}),
            ),
            (
                "session.acquire_control",
                json!({"result": control_granted()}),
            ),
            ("session.detach", Value::Null),
        ],
    )
    .await;
    failures.record(
        "outcome_unknown",
        "session detach, the connection drops under the call",
        &opi_at(&url, &["--json", "session", "detach"]).await,
    );
    let url = binary_frame_hub().await;
    failures.record(
        "transport",
        "session list, the Hub answers with a binary frame",
        &opi_at(&url, &["--json", "session", "list"]).await,
    );
    let url = closing_hub("session.list").await;
    failures.record(
        "connection_closed",
        "session list, the Hub sends a close frame instead of the answer",
        &opi_at(&url, &["--json", "session", "list"]).await,
    );
    flash_outcome_unknown(failures, image).await;
}

/// Flash program, scripted hub answers an unknown outcome word
async fn flash_outcome_unknown(failures: &mut Failures, image: &str) {
    let mut answers = session_answers();
    answers.push(("flash.program", flash_answer(UNKNOWN_OUTCOME, &[])));
    let url = scripted_hub(true, answers).await;
    failures.record(
        "flash_outcome_unknown",
        "flash program, the Hub answers an outcome word this build does not know",
        &opi_at(
            &url,
            &[
                "--json",
                "flash",
                "program",
                image,
                "--base-address",
                FLASH,
                "--yes",
            ],
        )
        .await,
    );
    // Semihosting: the hub's read answers with the firmware's error exit
    let exit = json!({"success": false, "reason": ADP_STOPPED_APPLICATION_EXIT, "exit_status": 3});
    let url = fake_hub(
        accepted(),
        vec![(
            "semihosting.read",
            json!({"result": {"text": "", "stream": "stdout", "next": 0, "lost": 0,
                "unsupported": 0, "stopped": "idle", "exit": exit}}),
        )],
    )
    .await;
    failures.record(
        "firmware_failed",
        "semihosting, the firmware exits with an error",
        &opi_at(&url, &["--json", "semihosting", "--session", STUB_SESSION]).await,
    );
    // Semihosting: the session closes before the firmware exits
    let url = fake_hub(accepted(), vec![("semihosting.read", unknown_session())]).await;
    failures.record(
        "session_closed",
        "semihosting, the session closes before the firmware exits",
        &opi_at(&url, &["--json", "semihosting", "--session", STUB_SESSION]).await,
    );
}

/// Files and flags, no hub contact
fn with_files_and_flags(failures: &mut Failures, dir: &Path) {
    let data = data_with_session_file();
    let kept = dir.join("kept.json");
    std::fs::write(&kept, "kept").unwrap();
    let missing_dir = dir.join("no-such-dir").join("report.json");
    for (name, case, output, extra) in [
        (
            "output_exists",
            "the report file exists",
            &kept,
            &["--json", "--yes"][..],
        ),
        (
            "unwritable_file",
            "the report file's folder does not exist",
            &missing_dir,
            &["--json", "--yes"][..],
        ),
        ("usage", "--json without --yes", &kept, &["--json"][..]),
    ] {
        failures.record(name, case, &diagnostics_create(data.path(), output, extra));
    }
    let missing = dir.join("missing.jsonl");
    failures.record(
        "unreadable_file",
        "log show of a file that does not exist",
        &offline(&["--json", "log", "show", missing.to_str().unwrap()]),
    );
    let not_elf = dir.join("notes.txt");
    std::fs::write(&not_elf, b"not an ELF file\n").unwrap();
    let stripped = dir.join("stripped.elf");
    std::fs::write(&stripped, TestElf::new().without_symtab().bytes()).unwrap();
    for (name, case, elf) in [
        (
            "not_elf",
            "rtt --elf of a text file",
            not_elf.to_str().unwrap().to_owned(),
        ),
        (
            "no_symbol_table",
            "rtt --elf of an ELF with no symbol table",
            stripped.to_str().unwrap().to_owned(),
        ),
        (
            "no_symbol",
            "rtt --elf of an ELF with no control block symbol",
            elf_with(dir, "other.elf", &["tick_count"]),
        ),
    ] {
        failures.record(name, case, &offline(&["--json", "rtt", "--elf", &elf]));
    }
}

/// Own failures of opi update, one release site each
fn updating(failures: &mut Failures) {
    let mismatch = Site::new(NEWER, INSTALLS);
    mismatch.put_sums(NEWER, "");
    for (name, case, site) in [
        (
            "release_unreachable",
            "the newest install.sh names no release",
            Site::new("none", INSTALLS),
        ),
        (
            "release_mismatch",
            "the script has no line in sha256.sum",
            mismatch,
        ),
        (
            "update_refused",
            "the script ends 10 with a line",
            Site::new(NEWER, &ends(&["refused"], 10)),
        ),
        (
            "update_failed",
            "the script ends 1",
            Site::new(NEWER, &ends(&[], 1)),
        ),
    ] {
        failures.record(name, case, &site.opi(&["--json", "update", "--yes"]));
    }
}

/// Names no run here makes, with why and the pinning test
fn unreached(failures: &mut Failures) {
    failures.unreached(
        "hub_access",
        "needs the pinned connect",
        Some("a_hub_key_refusal_exits_3_named_hub_access_with_the_clients_text"),
    );
    failures.unreached(
        "hub_stopped",
        "needs a call cut by a Hub stop; the in-process Hub answers before it stops",
        Some("a_read_call_cut_by_a_stop_exits_3_hub_stopped_and_a_changing_one_9_outcome_unknown"),
    );
    failures.unreached(
        "hub_exited",
        "needs an opi-hub on the search path that exits before it answers",
        Some("a_hub_that_exits_before_it_answers_exits_3_and_its_output_is_in_the_log"),
    );
    failures.unreached(
        "hub_still_starting",
        "needs a started Hub silent past the 10 s start wait, left running",
        Some("a_hub_that_does_not_answer_in_time_exits_3_names_its_log_and_keeps_starting"),
    );
    failures.unreached(
        "hub_still_running",
        "needs a Hub that keeps its record past the Hub's stop bound",
        Some("a_hub_that_answers_stop_and_stays_is_still_running_after_the_stop_wait"),
    );
    failures.unreached(
        "not_halted",
        "needs a core that is locked up or detached; the scripted worker keeps its core halted or running",
        Some("a_core_that_cannot_halt_exits_5_not_halted_with_its_state"),
    );
    failures.unreached(
        "not_confirmed",
        "needs a terminal to answer no; test runs have none",
        None,
    );
    failures.unreached(
        "timeout",
        "needs the client's call deadline to pass; the RTT down channel's 10 s give-up names it in a note",
        Some("a_full_down_channel_is_timeout_naming_the_channel"),
    );
    failures.unreached(
        "interrupted",
        "needs a signal to the opi-cli process",
        Some("ctrl_c_during_a_read_ends_10_interrupted"),
    );
    failures.unreached(
        "stdout_closed",
        "needs the reader of opi-cli's stdout to leave during a run",
        Some("a_reader_closing_stdout_ends_9_stdout_closed"),
    );
    failures.unreached(
        "internal",
        "a typed result that does not encode as JSON; no input makes one",
        None,
    );
}

fn read_golden(path: &str) -> Value {
    serde_json::from_str(&golden_text(path)).unwrap()
}

fn keys(value: &Value) -> BTreeSet<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

/// Two name lists hold the same names
fn assert_same(listed: &BTreeSet<String>, held: &BTreeSet<String>, what: [&str; 2]) {
    let [listed_in, held_in] = what;
    assert_eq!(
        listed.difference(held).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "in {listed_in}, not in {held_in}"
    );
    assert_eq!(
        held.difference(listed).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "in {held_in}, not in {listed_in}"
    );
}

/// A test function of this name under tests/ or src/
fn test_exists(name: &str) -> bool {
    let root = crate_root();
    let wanted = format!("fn {name}(");
    ["tests", "src"].iter().any(|dir| {
        paths_under(&root.join(dir)).iter().any(|path| {
            path.extension().is_some_and(|extension| extension == "rs")
                && std::fs::read_to_string(path).unwrap().contains(&wanted)
        })
    })
}

/// Own failure names docs/errors.md lists
fn listed_error_names() -> BTreeSet<String> {
    let page = golden_text("docs/errors.md");
    let start = page
        .find("one of these names:")
        .expect("the own failure list in docs/errors.md");
    let mut items: Vec<String> = Vec::new();
    for line in page[start..].lines().skip(1) {
        if let Some(item) = line.strip_prefix("  - ") {
            items.push(item.to_owned());
        } else if let (Some(rest), Some(item)) = (line.strip_prefix("    "), items.last_mut()) {
            item.push(' ');
            item.push_str(rest);
        } else {
            break;
        }
    }
    let mut names = BTreeSet::new();
    for item in &items {
        let (head, _) = item.split_once(": ").expect("a name, then its meaning");
        for (index, part) in head.split('`').enumerate() {
            if index % 2 == 1 {
                names.insert(part.to_owned());
            }
        }
    }
    names
}

#[test]
fn every_command_path_has_a_results_entry_and_every_entry_names_a_path() {
    let results = read_golden(RESULTS);
    let paths: BTreeSet<String> = command_paths().into_iter().collect();
    let entries = keys(&results);
    assert_same(&paths, &entries, ["the command tree", RESULTS]);
    for (path, entry) in results.as_object().unwrap() {
        assert!(
            entry["document"].is_object(),
            "{path} has no document shape"
        );
    }
}

#[test]
fn the_errors_page_lists_the_own_failure_names_errors_json_holds() {
    let errors = read_golden(ERRORS);
    let listed = listed_error_names();
    let held = keys(&errors);
    assert_same(&listed, &held, ["the docs/errors.md list", ERRORS]);
    for (name, entry) in errors.as_object().unwrap() {
        if let Some(test) = entry.get("pinned_by") {
            let test = test.as_str().unwrap();
            assert!(
                test_exists(test),
                "{name}: no fn {test} under tests/ or src/"
            );
        } else if entry.get("unreached").is_none() {
            assert!(entry["exit"].is_u64(), "{name} has no exit: {entry}");
        }
    }
}

#[test]
fn every_environment_name_names_a_test_that_exists_or_a_reason() {
    let environment = read_golden(ENVIRONMENT);
    let names = environment["names"].as_object().expect("names");
    assert!(!names.is_empty());
    for (name, entry) in names {
        assert!(entry["meaning"].is_string(), "{name} has no meaning");
        match (entry.get("test"), entry.get("reason")) {
            (Some(test), None) => {
                let test = test.as_str().unwrap();
                assert!(
                    test_exists(test),
                    "{name}: no fn {test} under tests/ or src/"
                );
            }
            (None, Some(reason)) => assert!(reason.is_string(), "{name}"),
            _ => panic!("{name} needs a test or a reason, not both: {entry}"),
        }
    }
    for (name, reason) in environment["out"].as_object().expect("out") {
        assert!(reason.is_string(), "{name}");
    }
}
