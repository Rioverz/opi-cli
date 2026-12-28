//! `OPI_SESSION` as the session of every command that takes --session

mod common;

use std::collections::BTreeSet;
use std::process::Output;

use common::hub::{
    FLASH, RAM, Requests, STUB_SESSION, attach, code, hub_with, image, listing, methods, one_probe,
    opi_at, opi_off_runtime, recording_hub, stderr, stdout, stub_status, url_of,
};
use common::{
    Running, document, example, interrupt, last_document, opi_command, own_process_group, temp_dir,
};
use opi_hub::HubServerTask;
use serde_json::{Value, json};

/// The variable that names the session
const VARIABLE: &str = "OPI_SESSION";
/// How a failure says the id came from the variable
const FROM_VARIABLE: &str = "from OPI_SESSION";
/// Second session a stub hub lists
const OTHER_SESSION: &str = "sess-0000000000000000000000000000002b";
/// Session id no hub opened
const STALE_SESSION: &str = "sess-ffffffffffffffffffffffffffffffff";
/// Variable value that is no session id
const NOT_AN_ID: &str = "nonsense";
/// Exit of a usage error
const USAGE: Option<i32> = Some(2);
/// Exit of a hub state refusal
const STATE: Option<i32> = Some(5);
/// Exit of a detach whose target state is uncertain, as the scripted worker leaves it, and of a
/// closed session's semihosting
const UNCERTAIN: Option<i32> = Some(9);

/// Run opi-cli on hub url with the variable set to value
async fn opi_with(url: &str, value: &str, words: &[&str]) -> Output {
    let mut args = vec!["--hub", url];
    args.extend(words);
    opi_off_runtime(&args, &[(VARIABLE, value)]).await
}

/// opi-hub with two probes
async fn two_probe_hub() -> HubServerTask {
    hub_with(example("two_probe_worker"), &["success"]).await
}

/// A session on each of the hub's two probes
async fn two_sessions(url: &str) -> (String, String) {
    (
        attach(url, &["--probe", "scripted-probe"]).await,
        attach(url, &["--probe", "scripted-probe-2"]).await,
    )
}

/// Status of one session, named by flag
async fn status(url: &str, id: &str) -> Value {
    let output = opi_at(url, &["--json", "session", "status", "--session", id]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    document(&output)["result"].clone()
}

/// Stub hub that lists two live sessions and refuses every change
async fn two_session_stub() -> (String, Requests) {
    let mut other = stub_status("halted", &Value::Null);
    other["session_id"] = json!(OTHER_SESSION);
    let mut answers = listing(&[other, stub_status("halted", &Value::Null)]);
    answers.push(("probe.list", one_probe()));
    recording_hub(true, answers).await
}

/// Every session id the requests from this one on named
fn sessions_named(requests: &Requests, from: usize) -> BTreeSet<String> {
    requests.lock().unwrap()[from..]
        .iter()
        .filter_map(|request| request["params"]["session_id"].as_str())
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_session_command_acts_on_the_variables_session_and_the_flag_wins() {
    let dir = temp_dir();
    let image = image(dir.path());
    let image = image.to_str().unwrap();
    let commands: [&[&str]; 25] = [
        &["session", "status"],
        &["session", "capabilities"],
        &["session", "detach"],
        &["debug", "halt"],
        &["debug", "run"],
        &["debug", "step"],
        &["debug", "reset"],
        &["debug", "reset-halt"],
        &["debug", "stop-reason"],
        &["reg", "list"],
        &["reg", "read", "pc"],
        &["reg", "write", "r0", "1"],
        &["mem", "read", RAM, "4"],
        &["mem", "write", RAM, "00"],
        &["stack"],
        &["bp", "set", FLASH],
        &["bp", "clear", FLASH],
        &["wp", "set", RAM, "--access", "write"],
        &["wp", "clear", RAM],
        &["flash", "program", image, "--base-address", FLASH],
        &["flash", "verify", image, "--base-address", FLASH],
        &["flash", "erase", "--yes"],
        &["control", "force", "--reason", "r", "--yes"],
        &["semihosting"],
        &["rtt"],
    ];
    let (url, requests) = two_session_stub().await;
    let only = |id: &str| BTreeSet::from([id.to_owned()]);
    for words in commands {
        let from = requests.lock().unwrap().len();
        let output = opi_with(&url, OTHER_SESSION, words).await;
        assert_eq!(
            sessions_named(&requests, from),
            only(OTHER_SESSION),
            "{words:?}: {output:?}"
        );

        let from = requests.lock().unwrap().len();
        let mut named = words.to_vec();
        named.extend(["--session", STUB_SESSION]);
        let output = opi_with(&url, OTHER_SESSION, &named).await;
        assert_eq!(
            sessions_named(&requests, from),
            only(STUB_SESSION),
            "{named:?}: {output:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blank_variable_counts_as_unset() {
    let hub = two_probe_hub().await;
    let url = url_of(&hub);
    let only = attach(&url, &["--probe", "scripted-probe"]).await;
    for blank in ["", "  "] {
        let output = opi_with(&url, blank, &["--json", "session", "status"]).await;
        assert_eq!(code(&output), Some(0), "{blank:?}: {output:?}");
        assert_eq!(document(&output)["result"]["session_id"], only.as_str());
    }
    attach(&url, &["--probe", "scripted-probe-2"]).await;
    for blank in ["", "  "] {
        let output = opi_with(&url, blank, &["--json", "debug", "halt"]).await;
        assert_eq!(code(&output), USAGE, "{blank:?}: {output:?}");
        assert_eq!(document(&output)["error"]["name"], "session_needed");
    }
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_variable_that_is_no_session_id_is_a_usage_error_before_the_hub_is_asked() {
    let (url, requests) = two_session_stub().await;
    for words in [
        &["--json", "debug", "halt"][..],
        &["--json", "session", "status"],
        &["--json", "gdb"],
    ] {
        let output = opi_with(&url, NOT_AN_ID, words).await;
        assert_eq!(code(&output), USAGE, "{words:?}: {output:?}");
        assert!(stderr(&output).contains(VARIABLE), "{words:?}: {output:?}");
    }
    assert_eq!(methods(&requests), Vec::<String>::new());

    // Command with no session to pick
    let output = opi_with(&url, NOT_AN_ID, &["probe", "list"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
}

/// The one live session left is what a fallback would take
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_variable_is_the_hubs_refusal_naming_it_and_the_live_session_stays_as_it_was() {
    let hub = two_probe_hub().await;
    let url = url_of(&hub);
    let (first, second) = two_sessions(&url).await;
    let output = opi_at(&url, &["debug", "run", "--session", &second]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");

    let output = opi_with(&url, &first, &["session", "detach"]).await;
    assert_eq!(code(&output), UNCERTAIN, "{output:?}");
    let before = status(&url, &second).await;
    assert_eq!(before["run_state"], "running", "{before}");

    for stale in [first.as_str(), STALE_SESSION] {
        let output = opi_with(&url, stale, &["--json", "debug", "halt"]).await;
        assert_eq!(code(&output), STATE, "{output:?}");
        let refused = document(&output);
        assert_eq!(
            refused["error"]["data"]["code"], "unknown_session",
            "{refused}"
        );
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(FROM_VARIABLE), "{message}");
        let output = opi_with(&url, stale, &["debug", "halt"]).await;
        assert!(stderr(&output).contains(FROM_VARIABLE), "{output:?}");

        // Same id as a flag, the variable set too
        let words = ["--json", "debug", "halt", "--session", stale];
        let output = opi_with(&url, stale, &words).await;
        assert_eq!(code(&output), STATE, "{output:?}");
        assert!(!stderr(&output).contains(VARIABLE), "{output:?}");
        assert!(!stdout(&output).contains(VARIABLE), "{output:?}");

        let output = opi_with(&url, stale, &["--json", "semihosting"]).await;
        assert_eq!(code(&output), UNCERTAIN, "{output:?}");
        let closed = last_document(&output);
        assert_eq!(closed["error"]["name"], "session_closed", "{closed}");
        let message = closed["error"]["message"].as_str().unwrap();
        assert!(message.contains(FROM_VARIABLE), "{message}");
        let words = ["--json", "semihosting", "--session", stale];
        let output = opi_with(&url, stale, &words).await;
        assert_eq!(code(&output), UNCERTAIN, "{output:?}");
        let closed = last_document(&output);
        assert_eq!(closed["error"]["name"], "session_closed", "{closed}");
        assert!(!closed.to_string().contains(VARIABLE), "{closed}");
    }
    assert_eq!(status(&url, &second).await, before);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_shows_a_detached_session_the_variable_names() {
    let mut detached = stub_status("detached", &json!("probe_lost"));
    detached["session_id"] = json!(OTHER_SESSION);
    let answers = listing(&[detached, stub_status("halted", &Value::Null)]);
    let (url, requests) = recording_hub(true, answers).await;
    let output = opi_with(&url, OTHER_SESSION, &["--json", "session", "status"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let shown = document(&output);
    assert_eq!(shown["result"]["run_state"], "detached", "{shown}");
    assert_eq!(
        sessions_named(&requests, 0),
        BTreeSet::from([OTHER_SESSION.to_owned()])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_ignores_the_variable_and_shows_every_session() {
    let hub = two_probe_hub().await;
    let url = url_of(&hub);
    let (first, second) = two_sessions(&url).await;
    for value in [first.as_str(), STALE_SESSION, NOT_AN_ID] {
        let (mut command, _data) = opi_command(&["--hub", &url, "--json", "session", "watch"]);
        own_process_group(&mut command);
        let child = command
            .env(VARIABLE, value)
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut watch = Running::of(child);
        let snapshot = watch.json_line();
        let shown: BTreeSet<&str> = snapshot["snapshot"]["sessions"]
            .as_array()
            .unwrap_or_else(|| panic!("{value}: {snapshot}"))
            .iter()
            .filter_map(|entry| entry["status"]["session_id"].as_str())
            .collect();
        assert_eq!(shown, BTreeSet::from([first.as_str(), second.as_str()]));

        // Event of the session the variable does not name
        let output = opi_at(&url, &["debug", "run", "--session", &second]).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        watch.until(&second);
        let (exit, _) = watch.signalled(interrupt).await;
        assert_eq!(exit, Some(0), "{value}");
    }
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gdb_follows_the_variable_and_a_named_probe_wins_over_it() {
    let hub = two_probe_hub().await;
    let url = url_of(&hub);
    let (first, second) = two_sessions(&url).await;
    let line = async |id: &str| {
        let status = status(&url, id).await;
        let address = status["gdb_address"].as_str().unwrap();
        format!("target extended-remote {address}\n")
    };
    let (first_line, second_line) = (line(&first).await, line(&second).await);
    assert_ne!(first_line, second_line);

    for (id, its_line) in [(&first, &first_line), (&second, &second_line)] {
        let output = opi_with(&url, id, &["gdb"]).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        assert_eq!(&stdout(&output), its_line);
        assert!(stderr(&output).contains(VARIABLE), "{output:?}");
    }
    // Probe flag, the variable not even read
    for value in [second.as_str(), STALE_SESSION, NOT_AN_ID] {
        let output = opi_with(&url, value, &["gdb", "--probe", "scripted-probe"]).await;
        assert_eq!(code(&output), Some(0), "{value}: {output:?}");
        assert_eq!(stdout(&output), first_line, "{value}");
        assert!(!stderr(&output).contains(VARIABLE), "{output:?}");
    }
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gdb_with_a_stale_variable_exits_2_naming_it_and_attaches_nothing() {
    let (url, requests) = two_session_stub().await;
    let output = opi_with(&url, STALE_SESSION, &["--json", "gdb"]).await;
    assert_eq!(code(&output), USAGE, "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "unknown_session", "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains(STALE_SESSION), "{message}");
    assert!(message.contains(FROM_VARIABLE), "{message}");
    assert!(!methods(&requests).contains(&"session.attach".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gdb_on_a_detached_session_is_a_usage_error_and_attaches_nothing() {
    let mut detached = stub_status("detached", &json!("probe_lost"));
    detached["session_id"] = json!(OTHER_SESSION);
    let mut answers = listing(&[detached, stub_status("halted", &Value::Null)]);
    answers.push(("probe.list", one_probe()));
    let (url, requests) = recording_hub(true, answers).await;
    let by_variable = opi_with(&url, OTHER_SESSION, &["gdb"]).await;
    let by_flag = opi_at(&url, &["gdb", "--session", OTHER_SESSION]).await;
    for output in [by_variable, by_flag] {
        assert_eq!(code(&output), USAGE, "{output:?}");
        assert_eq!(stdout(&output), "", "{output:?}");
        let message = stderr(&output);
        assert!(message.contains(OTHER_SESSION), "{message}");
        assert!(message.contains("detached"), "{message}");
    }
    assert!(!methods(&requests).contains(&"session.attach".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_prints_the_variable_with_the_new_id_and_no_shell_syntax() {
    let hub = two_probe_hub().await;
    let url = url_of(&hub);
    let output = opi_at(&url, &["session", "attach", "--probe", "scripted-probe"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let sessions = document(&opi_at(&url, &["--json", "session", "list"]).await);
    let id = sessions["result"]["sessions"][0]["session_id"]
        .as_str()
        .unwrap();
    let out = stdout(&output);
    let hints: Vec<&str> = out.lines().filter(|line| line.contains(VARIABLE)).collect();
    assert_eq!(
        hints,
        [format!(
            "to make it the default in this terminal, set OPI_SESSION={id}"
        )],
        "{out}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_says_when_the_variable_still_names_something_else() {
    let mut status = stub_status("halted", &Value::Null);
    status["target"] = json!({"probe_rs_target": "STM32F072RB", "transport": "swd",
        "provenance": "builtin", "identity_confidence": "explicit"});
    let attached = json!({"result": {"operation_id": 1, "status": status}});
    let answers = vec![("probe.list", one_probe()), ("session.attach", attached)];
    let (url, _) = recording_hub(true, answers).await;
    for (value, told) in [
        (OTHER_SESSION, true),
        (NOT_AN_ID, true),
        (STUB_SESSION, false),
        (" ", false),
    ] {
        let output = opi_with(&url, value, &["session", "attach"]).await;
        assert_eq!(code(&output), Some(0), "{value:?}: {output:?}");
        let out = stdout(&output);
        let still = format!(
            "OPI_SESSION is still {value}: commands without --session use that value, \
             not this session"
        );
        assert_eq!(out.lines().last() == Some(&still), told, "{value:?}: {out}");
        assert_eq!(out.contains("is still"), told, "{value:?}: {out}");
    }
}
