//! Halt wait step of every run state

use super::{Waited, halt_wait_step};
use opi_protocol::{RunState, SessionStatus};
use serde_json::json;

fn status(run_state: &RunState) -> SessionStatus {
    serde_json::from_value(json!({
        "session_id": "sess-0000000000000000000000000000002a", "run_state": run_state,
        "controller": null, "target": null, "target_epoch": 1,
        "stop_reason": null, "detached_reason": null,
        "gdb_address": null, "gdb_port_fallback": false,
    }))
    .unwrap()
}

#[test]
fn only_halted_ends_the_wait_and_running_recovering_or_not_read_keep_it() {
    for (run_state, waited) in [
        (RunState::Halted, Waited::Done),
        (RunState::Running, Waited::Wait),
        (RunState::Recovering, Waited::Wait),
        (RunState::NotRead, Waited::Wait),
        (RunState::Detached, Waited::Stopped),
        (RunState::LockedUp, Waited::Stopped),
        (RunState::Unknown("frozen".into()), Waited::Stopped),
    ] {
        assert_eq!(halt_wait_step(&status(&run_state)), waited, "{run_state:?}");
    }
}
