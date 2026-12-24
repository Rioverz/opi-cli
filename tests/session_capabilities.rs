//! Session capabilities on in-process opi-hub, scripted unit counts

mod common;

use std::process::Output;

use common::document;
use common::hub::{TARGET, code, hub, opi_at, pin, stdout, unowned_session, url_of};
use serde_json::Value;

/// Unsupported feature lines, exact text
const SOFTWARE_BREAKPOINTS: &str =
    "  software breakpoints: no (opi-hub does not support them yet)\n";
const TRACE: &str = "  trace: no (opi-hub has no trace yet)\n";

/// Capability field names as session capabilities prints them
const NAMES: [&str; 11] = [
    "debug",
    "flash",
    "hardware breakpoints",
    "hardware breakpoint count",
    "software breakpoints",
    "watchpoints",
    "watchpoint count",
    "trace",
    "transport in use",
    "attach under reset",
    "largest memory block",
];

/// Session capabilities text and JSON, both exit 0
async fn session_capabilities(url: &str) -> (String, Value) {
    let output = opi_at(url, &["session", "capabilities"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let human = stdout(&output);
    let output = opi_at(url, &["--json", "session", "capabilities"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    (human, document(&output))
}

/// Field value from its sole line
fn field<'a>(human: &'a str, name: &str) -> &'a str {
    let prefix = format!("  {name}: ");
    let mut found = human.lines().filter_map(|line| line.strip_prefix(&prefix));
    let value = found.next().unwrap_or_else(|| panic!("no {name}: {human}"));
    assert!(found.next().is_none(), "{name} twice: {human}");
    value
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capabilities_prints_every_field_once_with_d2_and_the_breakpoint_count() {
    let hub = hub(&["pinned-breakpoints"]).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;

    let (human, found) = session_capabilities(&url).await;
    assert!(human.starts_with(&format!("session {id}\n")), "{human}");
    assert_eq!(human.lines().count(), 1 + NAMES.len(), "{human}");
    for name in NAMES {
        field(&human, name);
    }
    assert!(human.contains(SOFTWARE_BREAKPOINTS), "{human}");
    assert!(human.contains(TRACE), "{human}");

    let capabilities = &found["result"];
    let count = capabilities["hardware_breakpoint_count"].as_u64().unwrap();
    assert!(count > 0, "the scenario sets breakpoint units: {found}");
    assert_eq!(
        field(&human, "hardware breakpoint count"),
        count.to_string()
    );
    assert_eq!(field(&human, "hardware breakpoints"), "yes");
    // One line for the wire in use; the JSON keeps both booleans
    let wire = match (
        capabilities["swd"].as_bool(),
        capabilities["jtag"].as_bool(),
    ) {
        (Some(true), Some(false)) => "SWD",
        (Some(false), Some(true)) => "JTAG",
        (Some(true), Some(true)) => "SWD and JTAG",
        (Some(false), Some(false)) => "neither SWD nor JTAG",
        other => panic!("swd and jtag are booleans: {other:?} in {found}"),
    };
    assert_eq!(field(&human, "transport in use"), wire);
    pin("session-capabilities-breakpoints", found);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capabilities_prints_the_watchpoint_count_the_scenario_sets() {
    let hub = hub(&["pinned-comparators"]).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;

    let (human, found) = session_capabilities(&url).await;
    let capabilities = &found["result"];
    let count = capabilities["watchpoint_count"].as_u64().unwrap();
    assert!(count > 0, "the scenario sets comparators: {found}");
    assert_eq!(field(&human, "watchpoint count"), count.to_string());
    assert_eq!(field(&human, "watchpoints"), "yes");
    assert!(human.contains(SOFTWARE_BREAKPOINTS), "{human}");
    assert!(human.contains(TRACE), "{human}");
    pin("session-capabilities-comparators", found);
    hub.shutdown().await;
}

/// Exit code and error name of failed JSON run
fn refusal(output: &Output) -> (Option<i32>, Value) {
    (code(output), document(output)["error"]["name"].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capabilities_with_no_session_or_an_unknown_one_exits_as_session_status_does() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);

    let capabilities = opi_at(&url, &["--json", "session", "capabilities"]).await;
    let status = opi_at(&url, &["--json", "session", "status"]).await;
    assert_eq!(code(&capabilities), Some(2), "{capabilities:?}");
    assert_eq!(
        refusal(&capabilities),
        refusal(&status),
        "{capabilities:?} {status:?}"
    );

    let unknown = format!("sess-{:032x}", 1);
    let capabilities = opi_at(
        &url,
        &["--json", "session", "capabilities", "--session", &unknown],
    )
    .await;
    let status = opi_at(
        &url,
        &["--json", "session", "status", "--session", &unknown],
    )
    .await;
    assert_eq!(code(&capabilities), Some(5), "{capabilities:?}");
    assert_eq!(
        refusal(&capabilities),
        refusal(&status),
        "{capabilities:?} {status:?}"
    );
    hub.shutdown().await;
}
