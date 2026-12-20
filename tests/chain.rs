//! One opi-cli session from attach to detach on in-process opi-hub

mod common;

use common::hub::{FLASH, attach, code, image, opi_at, rtt_hub};
use common::{Running, TICKS, document, last_document, temp_dir};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_attaches_flashes_reads_rtt_steps_and_detaches_on_one_session() {
    let dir = temp_dir();
    let (hub, url) = rtt_hub().await;

    let id = attach(&url, &[]).await;

    let image = image(dir.path());
    let file = image.to_str().unwrap();
    let output = opi_at(
        &url,
        &["--json", "flash", "program", file, "--base-address", FLASH],
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = last_document(&output);
    assert_eq!(result["result"]["outcome"], "verified", "{result}");

    // The just-flashed session still gives the kept RTT text
    let mut run = Running::interruptible(&url, &["rtt", "--session", &id, "--from", "oldest"]);
    for tick in TICKS.lines() {
        assert_eq!(run.line(), tick);
    }
    run.interrupt();
    assert_eq!(run.exit().await, Some(0));

    for command in ["halt", "step"] {
        let output = opi_at(&url, &["--json", "debug", command]).await;
        assert_eq!(code(&output), Some(0), "{command}: {output:?}");
    }
    let output = opi_at(&url, &["--json", "session", "status"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let status = document(&output);
    assert_eq!(status["result"]["run_state"], "halted", "{status}");
    assert_eq!(status["result"]["stop_reason"], "step", "{status}");

    let output = opi_at(&url, &["--json", "session", "detach"]).await;
    assert_eq!(code(&output), Some(9), "{output:?}");
    let uncertain = document(&output);
    assert_eq!(uncertain["error"]["name"], "target_state_uncertain");
    assert_eq!(uncertain["error"]["data"]["outcome"], "released_unknown");
    let output = opi_at(&url, &["--json", "session", "list"]).await;
    assert_eq!(document(&output)["result"]["sessions"], json!([]));

    hub.shutdown().await;
}
