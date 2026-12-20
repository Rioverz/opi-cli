//! Two changing commands on one session against in-process opi-hub

mod common;

use common::hub::{client, code, controller, log_lines, opi_at, stderr};
use common::{HeldFlash, document};

/// Halt during held flash refused naming holder
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_halt_during_a_held_flash_is_refused_naming_its_client_and_the_flash_runs_once() {
    let mut held = HeldFlash::start("flash-user", false).await;
    let (url, id) = (held.url.clone(), held.id);
    let watcher = client(&url, "watcher").await;
    let start = log_lines(&held.log).len();

    // Refuse halt with only status reads sent
    let output = opi_at(&url, &["--json", "debug", "halt"]).await;
    assert_eq!(code(&output), Some(6), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["name"], "no_controller", "{refused}");
    assert_eq!(
        refused["error"]["data"]["controller"]["client_id"], "flash-user",
        "{refused}"
    );
    assert!(
        stderr(&output).contains("controlled by flash-user; nothing was changed"),
        "{output:?}"
    );
    let sent = log_lines(&held.log).split_off(start);
    assert!(sent.iter().all(|line| line == "status"), "{sent:?}");
    assert_eq!(
        controller(&watcher, id).await.as_deref(),
        Some("flash-user"),
        "the lease did not move"
    );

    // End flash once with no controller left
    let flashed = held.finish().await;
    assert_eq!(code(&flashed), Some(0), "{flashed:?}");
    let lines = log_lines(&held.log);
    let programs = lines
        .iter()
        .filter(|line| line.starts_with("flash_program"))
        .count();
    assert_eq!(programs, 1, "{lines:?}");
    assert_eq!(
        controller(&watcher, id).await,
        None,
        "control released after the flash"
    );
    watcher.close().await;

    // Halt again once flash ended
    let output = opi_at(&url, &["--json", "debug", "halt"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let added = log_lines(&held.log).split_off(lines.len());
    assert!(
        added.iter().any(|line| line.starts_with("halt")),
        "{added:?}"
    );

    held.hub.shutdown().await;
}
