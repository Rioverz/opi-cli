use serde_json::{Value, json};

use super::*;

const SESSION: &str = "sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e";
/// 2024-03-09 16:00:01.000 UTC
const T: u64 = 1_710_000_001_000;
const OTHER_SESSION: &str = "sess-00000000000000000000000000000001";

pub(crate) fn operation(
    id: Option<u64>,
    kind: &str,
    phase: &str,
    origin: Value,
    extra: Value,
) -> Value {
    let mut params = json!({
        "event_seq": 1,
        "time_ms": T,
        "session_id": SESSION,
        "operation": {"kind": kind, "operation_id": id},
        "phase": phase,
    });
    params["origin"] = origin;
    if let Value::Object(members) = extra {
        for (name, value) in members {
            params[name] = value;
        }
    }
    params
}

fn cli() -> Value {
    json!({"client_id": "cli", "connection_id": 7, "kind": "rpc"})
}

fn gdb() -> Value {
    json!({"connection_id": 9, "kind": "gdb"})
}

#[test]
fn a_flash_reads_as_its_size_base_format_and_bytes_written() {
    let issued = operation(
        Some(12),
        "flash.program",
        "issued",
        cli(),
        json!({"summary": {"image_bytes": 57344, "base_address": 0x0800_0000u64, "format": "raw"}}),
    );
    assert_eq!(
        feed_line("session.operation", &issued),
        "#12 16:00:01.000 cli flash_program 56 KiB @0x08000000 (raw)"
    );
    let result = operation(
        Some(12),
        "flash.program",
        "result",
        cli(),
        json!({"duration_ms": 6360, "summary": {"bytes_written": 57344, "outcome": "verified"}}),
    );
    assert_eq!(
        feed_line("session.operation", &result),
        "#12 16:00:01.000 hub ok 6.36 s, 57344 bytes written"
    );
    let progress = json!({"bytes_done": 2048, "event_seq": 50, "operation_id": 12,
        "session_id": SESSION, "stage": "program", "time_ms": T, "total_bytes": 4096});
    assert_eq!(
        feed_line("flash.progress", &progress),
        "#12 16:00:01.000 hub program 2.0 KiB / 4.0 KiB"
    );
}

#[test]
fn a_verify_failed_flash_says_so_in_place_of_ok() {
    let result = operation(
        Some(3),
        "flash.program",
        "result",
        cli(),
        json!({"duration_ms": 20, "summary": {"bytes_written": 512, "outcome": "verify_failed"}}),
    );
    assert_eq!(
        feed_line("session.operation", &result),
        "#3 16:00:01.000 hub verify_failed 20 ms, 512 bytes written"
    );
}

#[test]
fn sixteen_bytes_show_as_hex_pairs_and_a_longer_read_its_length_only() {
    let issued = operation(
        Some(13),
        "debug.read_memory",
        "issued",
        cli(),
        json!({"summary": {"address": 0x2000_0000u64, "length": 16}}),
    );
    assert_eq!(
        feed_line("session.operation", &issued),
        "#13 16:00:01.000 cli debug_read_memory 16 B @0x20000000"
    );
    let sixteen = operation(
        Some(13),
        "debug.read_memory",
        "result",
        cli(),
        json!({"duration_ms": 3, "summary": {"data": "AAECAwQFBgcICQoLDA0ODw=="}}),
    );
    assert_eq!(
        feed_line("session.operation", &sixteen),
        "#13 16:00:01.000 hub ok 3 ms, 00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f"
    );
    let longer = operation(
        Some(14),
        "debug.read_memory",
        "result",
        cli(),
        json!({"duration_ms": 3}),
    );
    assert_eq!(
        feed_line("session.operation", &longer),
        "#14 16:00:01.000 hub ok 3 ms"
    );
}

#[test]
fn a_refusal_names_the_holder_how_it_holds_and_since_when() {
    let refused = operation(
        None,
        "debug.halt",
        "refused",
        cli(),
        json!({"error": {"code": "no_controller", "hold": "gdb", "since_ms": 1_710_000_000_000u64,
            "holder": {"client_id": "gdb", "connection_id": 9, "kind": "gdb", "role": "controller"}}}),
    );
    assert_eq!(
        feed_line("session.operation", &refused),
        "-- 16:00:01.000 cli debug_halt refused no_controller: held by gdb (gdb) since 16:00:00"
    );
}

#[test]
fn a_key_change_says_from_to_how_and_why() {
    let forced = json!({"event_seq": 42, "time_ms": T, "session_id": SESSION, "how": "force",
        "reason": "bench reset",
        "from": {"client_id": "cli", "connection_id": 7, "kind": "rpc", "role": "controller"},
        "to": {"connection_id": 9, "kind": "rpc", "role": "controller"}});
    assert_eq!(
        feed_line("session.control_changed", &forced),
        "-- 16:00:01.000 key cli -> conn-9 (force: \"bench reset\")"
    );
    let gdb_in = json!({"event_seq": 44, "time_ms": T, "session_id": SESSION, "how": "acquire",
        "from": null, "to": {"connection_id": 9, "kind": "gdb", "role": "controller"}});
    assert_eq!(
        feed_line("session.control_changed", &gdb_in),
        "-- 16:00:01.000 key none -> gdb (acquire)"
    );
    let released = json!({"event_seq": 43, "time_ms": T, "session_id": SESSION, "how": "release",
        "from": {"client_id": "cli", "connection_id": 7, "kind": "rpc", "role": "controller"},
        "to": null});
    assert_eq!(
        feed_line("session.control_changed", &released),
        "-- 16:00:01.000 key cli -> none (release)"
    );
}

#[test]
fn register_breakpoint_state_and_recovery_lines() {
    let write = operation(
        Some(5),
        "debug.write_register",
        "issued",
        cli(),
        json!({"summary": {"register": "pc", "value": 0x0800_0101u64}}),
    );
    assert_eq!(
        feed_line("session.operation", &write),
        "#5 16:00:01.000 cli debug_write_register pc = 0x08000101"
    );
    let read = operation(
        Some(6),
        "debug.read_register",
        "result",
        cli(),
        json!({"duration_ms": 1, "summary": {"register": "r0", "value": 7}}),
    );
    assert_eq!(
        feed_line("session.operation", &read),
        "#6 16:00:01.000 hub ok 1 ms, r0, = 0x00000007"
    );
    let set = operation(
        Some(7),
        "debug.set_breakpoint",
        "issued",
        cli(),
        json!({"summary": {"address": 0x0800_0100u64, "breakpoint_kind": "hardware"}}),
    );
    assert_eq!(
        feed_line("session.operation", &set),
        "#7 16:00:01.000 cli debug_set_breakpoint @0x08000100 hardware"
    );
    let halted = operation(
        Some(8),
        "debug.reset",
        "result",
        cli(),
        json!({"duration_ms": 4, "summary": {"stop_reason": "reset"}}),
    );
    assert_eq!(
        feed_line("session.operation", &halted),
        "#8 16:00:01.000 hub ok 4 ms, stopped: reset"
    );
    let state = json!({"event_seq": 9, "time_ms": T, "session_id": SESSION,
        "status": {"run_state": "halted", "stop_reason": "user_halt"}});
    assert_eq!(
        feed_line("session.state_changed", &state),
        "-- 16:00:01.000 hub state halted (user_halt)"
    );
    let recovered = json!({"event_seq": 13, "time_ms": T, "session_id": SESSION,
        "reason": "target_lost", "target_epoch": 2});
    assert_eq!(
        feed_line("session.target_recovered", &recovered),
        "-- 16:00:01.000 hub recovered: target_lost (target epoch 2)"
    );
}

#[test]
fn what_this_build_does_not_know_prints_as_sent() {
    let unknown_phase = operation(Some(2), "debug.halt", "queued", cli(), json!({}));
    assert_eq!(
        feed_line("session.operation", &unknown_phase),
        "#2 16:00:01.000 hub debug_halt queued"
    );
    let unknown_kind = operation(
        Some(2),
        "debug.trace",
        "issued",
        cli(),
        json!({"summary": {"lanes": 4}}),
    );
    assert_eq!(
        feed_line("session.operation", &unknown_kind),
        "#2 16:00:01.000 cli debug_trace"
    );
    let unknown = json!({"x": 1});
    assert_eq!(
        feed_line("session.weather", &unknown),
        "-- --:--:--.--- hub session.weather {\"x\":1}"
    );
}

#[test]
fn a_cancelled_and_a_failed_command_and_a_missing_time() {
    let cancelled = operation(
        Some(11),
        "debug.halt",
        "cancelled",
        cli(),
        json!({"duration_ms": 40}),
    );
    assert_eq!(
        feed_line("session.operation", &cancelled),
        "#11 16:00:01.000 hub cancelled 40 ms"
    );
    let mut failed = operation(
        Some(11),
        "debug.halt",
        "result",
        cli(),
        json!({"duration_ms": 2, "error": {"code": "timeout", "detail": "deadline passed"}}),
    );
    assert_eq!(
        feed_line("session.operation", &failed),
        "#11 16:00:01.000 hub failed timeout: deadline passed, 2 ms"
    );
    failed.as_object_mut().unwrap().remove("time_ms");
    assert!(feed_line("session.operation", &failed).starts_with("#11 --:--:--.--- hub"));
}

#[test]
fn an_origin_without_a_label_is_its_connection_or_gdb() {
    let unlabelled = operation(
        Some(1),
        "debug.halt",
        "issued",
        json!({"connection_id": 4, "kind": "rpc"}),
        json!({}),
    );
    assert_eq!(
        feed_line("session.operation", &unlabelled),
        "#1 16:00:01.000 conn-4 debug_halt"
    );
    let gdb_issued = operation(Some(1), "debug.halt", "issued", gdb(), json!({}));
    assert_eq!(
        feed_line("session.operation", &gdb_issued),
        "#1 16:00:01.000 gdb debug_halt"
    );
}

#[test]
fn sizes_durations_and_times() {
    assert_eq!(size(512), "512 B");
    assert_eq!(size(1023), "1023 B");
    assert_eq!(size(4096), "4.0 KiB");
    assert_eq!(size(57344), "56 KiB");
    assert_eq!(size(1536 * 1024), "1.5 MiB");
    assert_eq!(size(12 * 1024 * 1024), "12 MiB");
    assert_eq!(size(10_239), "10 KiB");
    assert_eq!(size(1_048_575), "1.0 MiB");
    assert_eq!(duration(999), "999 ms");
    assert_eq!(duration(1000), "1.00 s");
    assert_eq!(duration(6360), "6.36 s");
    assert_eq!(clock(Some(T + 86_399_999 - 57_601_000)), "23:59:59.999");
    assert_eq!(clock(None), "--:--:--.---");
}

/// GDB block read from 0x20000000, 2 ms per block and gap ms apart
fn gdb_read(first: u64, blocks: u64, block: u64, gap: u64) -> Vec<Value> {
    let mut events = Vec::new();
    let mut time = T;
    for n in 0..blocks {
        let id = first + n;
        let mut issued = operation(
            Some(id),
            "debug.read_memory",
            "issued",
            gdb(),
            json!({"summary": {"address": 0x2000_0000 + n * block, "length": block}}),
        );
        issued["time_ms"] = json!(time);
        let mut result = operation(
            Some(id),
            "debug.read_memory",
            "result",
            gdb(),
            json!({"duration_ms": 2}),
        );
        time += 2;
        result["time_ms"] = json!(time);
        time += gap;
        events.push(issued);
        events.push(result);
    }
    events
}

fn feed_all(feed: &mut Feed, events: &[Value]) -> Vec<String> {
    let mut lines = Vec::new();
    for params in events {
        lines.extend(feed.push("session.operation", params));
    }
    lines.extend(feed.flush());
    lines
}

#[test]
fn a_gdb_read_in_blocks_folds_to_one_issued_and_one_result_line() {
    let mut feed = Feed::new(false);
    let lines = feed_all(&mut feed, &gdb_read(20, 4, 1024, 1));
    assert_eq!(
        lines,
        [
            "#20 16:00:01.000 gdb read 4.0 KiB @0x20000000 (4 reads)",
            "#20 16:00:01.011 hub ok 8 ms",
        ]
    );
    assert!(!feed.is_open());
}

#[test]
fn one_block_an_rpc_read_and_a_gap_past_the_bound_do_not_fold_together() {
    // One block prints issued and result lines as is
    let mut feed = Feed::new(false);
    let one = gdb_read(1, 1, 1024, 1);
    let lines = feed_all(&mut feed, &one);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0], feed_line("session.operation", &one[0]));

    // RPC client reads never fold
    let mut rpc = gdb_read(1, 3, 1024, 1);
    for params in &mut rpc {
        params["origin"] = cli();
    }
    assert_eq!(feed_all(&mut Feed::new(false), &rpc).len(), 6);

    // Gap past bound between second and third block makes two folds
    let mut split = gdb_read(1, 2, 1024, 1);
    let mut later = gdb_read(3, 2, 1024, 1);
    for params in &mut later {
        // Issue one ms past bound after first run ends, at T + 5
        params["time_ms"] = json!(params["time_ms"].as_u64().unwrap() + 6 + FOLD_GAP_MS);
        let address = params["summary"]["address"].as_u64();
        if let Some(address) = address {
            params["summary"]["address"] = json!(address + 2048);
        }
    }
    split.extend(later);
    let lines = feed_all(&mut Feed::new(false), &split);
    // Second fold times follow bound in same second
    const { assert!(11 + FOLD_GAP_MS <= 999) };
    let issued = format!(
        "#3 16:00:01.{:03} gdb read 2.0 KiB @0x20000800 (2 reads)",
        6 + FOLD_GAP_MS
    );
    let result = format!("#3 16:00:01.{:03} hub ok 4 ms", 11 + FOLD_GAP_MS);
    assert_eq!(
        lines,
        [
            "#1 16:00:01.000 gdb read 2.0 KiB @0x20000000 (2 reads)",
            "#1 16:00:01.005 hub ok 4 ms",
            issued.as_str(),
            result.as_str(),
        ]
    );
    // Gap exactly at bound still folds
    let mut edge = gdb_read(1, 2, 1024, FOLD_GAP_MS);
    edge.truncate(4);
    assert_eq!(feed_all(&mut Feed::new(false), &edge).len(), 2);
}

#[test]
fn another_event_or_a_refused_block_ends_the_fold_and_prints_after_it() {
    let mut events = gdb_read(1, 3, 1024, 1);
    let state = json!({"event_seq": 9, "time_ms": T + 50, "session_id": SESSION,
        "status": {"run_state": "running"}});
    let mut feed = Feed::new(false);
    let mut lines = Vec::new();
    // Two blocks, third issued, then state change
    for params in &events[..5] {
        lines.extend(feed.push("session.operation", params));
    }
    lines.extend(feed.push("session.state_changed", &state));
    assert_eq!(
        lines,
        [
            "#1 16:00:01.000 gdb read 2.0 KiB @0x20000000 (2 reads)".to_owned(),
            "#1 16:00:01.005 hub ok 4 ms".to_owned(),
            feed_line("session.operation", &events[4]),
            "-- 16:00:01.050 hub state running".to_owned(),
        ]
    );
    // Failed block result ends fold and prints as is
    events[5]["error"] = json!({"code": "memory_fault"});
    let lines = feed_all(&mut Feed::new(false), &events);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(lines[3].contains("hub failed memory_fault"), "{lines:?}");
}

#[test]
fn without_one_session_each_line_starts_with_its_session() {
    let mut feed = Feed::new(true);
    let issued = operation(Some(2), "debug.halt", "issued", cli(), json!({}));
    assert_eq!(
        feed.push("session.operation", &issued),
        ["3b4c5d6e #2 16:00:01.000 cli debug_halt"]
    );
    let lines = feed_all(&mut feed, &gdb_read(1, 2, 512, 1));
    assert!(
        lines.iter().all(|line| line.starts_with("3b4c5d6e ")),
        "{lines:?}"
    );
}

fn stop_notice() -> Value {
    json!({"stop": {"forced": false,
                    "caller": {"kind": "connection", "connection_id": 3, "client_id": "cli"},
                    "authority": "operator"},
           "sessions": [SESSION]})
}

/// 2024-03-09 16:00:12.345 UTC
const STOP_AT: u64 = 1_710_000_012_345;

#[test]
fn the_stop_line_is_the_plans_text_with_the_clock_passed_in() {
    assert_eq!(
        stopping_line(&stop_notice(), STOP_AT),
        "-- 16:00:12.345 hub stopping: forced=false by connection 3 (cli) authority=operator; \
         closes 1 session(s)"
    );
    // Signal stop, no session, other authority: all from the notice
    let notice = json!({"stop": {"forced": true, "caller": {"kind": "signal"}, "authority": "none"},
                        "sessions": []});
    assert_eq!(
        stopping_line(&notice, STOP_AT),
        "-- 16:00:12.345 hub stopping: forced=true by signal authority=none; closes 0 session(s)"
    );
    let mut two = stop_notice();
    two["sessions"] = json!([SESSION, OTHER_SESSION]);
    assert!(stopping_line(&two, STOP_AT).ends_with("; closes 2 session(s)"));
}

#[test]
fn a_stop_notice_that_does_not_read_prints_the_stop_as_sent_and_the_count_as_a_question_mark() {
    let notice = json!({"stop": {"forced": "maybe"}, "sessions": 3});
    assert_eq!(
        stopping_line(&notice, STOP_AT),
        r#"-- 16:00:12.345 hub stopping: {"forced":"maybe"}; closes ? session(s)"#
    );
    assert_eq!(stopping_text(&json!({})), "null; closes ? session(s)");
}

#[test]
fn the_stop_prints_the_open_fold_first_then_its_line_with_the_no_session_column() {
    let read = gdb_read(20, 4, 1024, 1);
    let mut feed = Feed::new(true);
    for params in &read {
        feed.push("session.operation", params);
    }
    assert!(feed.is_open());
    let lines = feed.stopping(&stop_notice(), STOP_AT);
    assert_eq!(
        lines,
        [
            "3b4c5d6e #20 16:00:01.000 gdb read 4.0 KiB @0x20000000 (4 reads)",
            "3b4c5d6e #20 16:00:01.011 hub ok 8 ms",
            "-------- -- 16:00:12.345 hub stopping: forced=false by connection 3 (cli) \
             authority=operator; closes 1 session(s)",
        ]
    );
    assert!(!feed.is_open());
    // One session watched: no column
    assert_eq!(
        Feed::new(false).stopping(&stop_notice(), STOP_AT),
        [stopping_line(&stop_notice(), STOP_AT)]
    );
}

#[test]
fn an_unknown_phase_word_prints_as_sent() {
    for (phase, line) in [
        (json!("queued"), "#2 16:00:01.000 hub debug_halt queued"),
        (json!(7), "#2 16:00:01.000 hub debug_halt 7"),
        (
            json!({"issued": null}),
            "#2 16:00:01.000 hub debug_halt {\"issued\":null}",
        ),
    ] {
        let mut params = operation(Some(2), "debug.halt", "issued", cli(), json!({}));
        params["phase"] = phase;
        assert_eq!(feed_line("session.operation", &params), line);
    }
    // A GDB read block with an unknown phase does not join a fold
    let mut queued = gdb_read(20, 1, 1024, 1).remove(0);
    queued["phase"] = json!("queued");
    let mut feed = Feed::new(false);
    assert_eq!(
        feed.push("session.operation", &queued),
        ["#20 16:00:01.000 hub debug_read_memory queued"]
    );
    assert!(!feed.is_open());
}

#[test]
fn an_unknown_origin_kind_prints_as_its_connection_and_does_not_fold() {
    let mut read = gdb_read(20, 2, 1024, 1);
    for params in &mut read {
        params["origin"] = json!({"connection_id": 9, "kind": "jtag"});
    }
    assert_eq!(
        feed_all(&mut Feed::new(false), &read),
        [
            "#20 16:00:01.000 conn-9 debug_read_memory 1.0 KiB @0x20000000",
            "#20 16:00:01.002 hub ok 2 ms",
            "#21 16:00:01.003 conn-9 debug_read_memory 1.0 KiB @0x20000400",
            "#21 16:00:01.005 hub ok 2 ms",
        ]
    );
    // An object is not the word gdb, nor is a missing connection
    for (origin, label) in [
        (json!({"connection_id": 9, "kind": {"gdb": null}}), "conn-9"),
        (json!({"kind": "jtag"}), "hub"),
    ] {
        let issued = operation(Some(1), "debug.halt", "issued", origin, json!({}));
        assert_eq!(
            feed_line("session.operation", &issued),
            format!("#1 16:00:01.000 {label} debug_halt")
        );
    }
    let seized = json!({"time_ms": T, "session_id": SESSION, "how": "force",
                        "from": {"role": "controller", "connection_id": 5, "kind": "jtag"},
                        "to": null});
    assert_eq!(
        feed_line("session.control_changed", &seized),
        "-- 16:00:01.000 key conn-5 -> none (force)"
    );
}

#[test]
fn each_notification_gives_the_base_feed_and_event_text() {
    use opi_protocol::Notification;
    let owner = |id: u64, label: &str, kind: &str| json!({"role": "controller", "connection_id": id, "client_id": label, "kind": kind});
    let rows = [
        (
            Notification::SessionStateChanged,
            json!({"time_ms": T, "session_id": SESSION,
                   "status": {"run_state": "halted", "stop_reason": "breakpoint"}}),
            "-- 16:00:01.000 hub state halted (breakpoint)",
            "run state halted",
        ),
        (
            Notification::SessionControlChanged,
            json!({"time_ms": T, "session_id": SESSION, "how": "force", "reason": "bench reset",
                   "from": owner(9, "gdb-1", "gdb"), "to": owner(7, "cli", "rpc")}),
            "-- 16:00:01.000 key gdb-1 -> cli (force: \"bench reset\")",
            "control gdb-1 -> cli",
        ),
        (
            Notification::SessionOperation,
            operation(Some(3), "debug.halt", "issued", cli(), json!({})),
            "#3 16:00:01.000 cli debug_halt",
            "debug.halt issued",
        ),
        (
            Notification::FlashProgress,
            json!({"time_ms": T, "session_id": SESSION, "operation_id": 12, "stage": "program",
                   "bytes_done": 28672, "total_bytes": 57344}),
            "#12 16:00:01.000 hub program 28 KiB / 56 KiB",
            "program 28 KiB / 56 KiB",
        ),
        (
            Notification::SessionTargetRecovered,
            json!({"time_ms": T, "session_id": SESSION, "reason": "lockup", "target_epoch": 2}),
            "-- 16:00:01.000 hub recovered: lockup (target epoch 2)",
            "recovered: lockup (target epoch 2)",
        ),
        (
            Notification::SessionSubscriptionOverflowed,
            json!({"time_ms": T, "lost": 3}),
            "-- 16:00:01.000 hub session.subscription_overflowed {\"lost\":3,\"time_ms\":1710000001000}",
            "{\"lost\":3,\"time_ms\":1710000001000}",
        ),
        (
            Notification::HubStopping,
            stop_notice(),
            "-- --:--:--.--- hub hub.stopping {\"sessions\":[\"sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e\"],\
             \"stop\":{\"authority\":\"operator\",\"caller\":{\"client_id\":\"cli\",\"connection_id\":3,\
             \"kind\":\"connection\"},\"forced\":false}}",
            "forced=false by connection 3 (cli) authority=operator; closes 1 session(s)",
        ),
    ];
    assert_eq!(rows.len(), Notification::ALL.len());
    for (notification, params, line, detail) in rows {
        let method = notification.name();
        let session = params["session_id"].as_str().unwrap_or("-");
        assert_eq!(feed_line(method, &params), line, "{method}");
        assert_eq!(
            crate::session::event_text(method, &params),
            format!("{method} {session}: {detail}\n"),
            "{method}"
        );
    }
}

#[test]
fn a_detached_state_line_names_the_detach_reason_after_the_stop_reason() {
    let state = |status: Value| json!({"time_ms": T, "session_id": SESSION, "status": status});
    for (status, line) in [
        (
            json!({"run_state": "detached", "detached_reason": "probe_needs_replug"}),
            "-- 16:00:01.000 hub state detached (probe_needs_replug)",
        ),
        (
            json!({"run_state": "detached", "detached_reason": null}),
            "-- 16:00:01.000 hub state detached",
        ),
        (
            json!({"run_state": "detached", "stop_reason": "user_halt",
                   "detached_reason": "reattach_failed"}),
            "-- 16:00:01.000 hub state detached (user_halt) (reattach_failed)",
        ),
        (
            json!({"run_state": "detached", "detached_reason": 7}),
            "-- 16:00:01.000 hub state detached",
        ),
    ] {
        assert_eq!(feed_line("session.state_changed", &state(status)), line);
    }
}

#[test]
fn a_programmed_or_unknown_flash_outcome_prints_as_sent() {
    for (outcome, word) in [
        (json!("programmed"), "programmed"),
        (json!("erased"), "erased"),
        (json!("partial"), "partial"),
        (json!("verified"), "ok"),
        (json!(7), "ok"),
    ] {
        let result = operation(
            Some(3),
            "flash.program",
            "result",
            cli(),
            json!({"duration_ms": 20, "summary": {"bytes_written": 512, "outcome": outcome}}),
        );
        assert_eq!(
            feed_line("session.operation", &result),
            format!("#3 16:00:01.000 hub {word} 20 ms, 512 bytes written")
        );
    }
}

#[test]
fn a_cancelled_line_names_its_reason_and_action_and_warns_when_uncertain() {
    let ended = |error: Value| {
        operation(
            Some(12),
            "debug.write_memory",
            "cancelled",
            cli(),
            json!({"duration_ms": 40, "error": error}),
        )
    };
    let write = ended(json!({"code": "cancelled", "action": "check_target",
        "target_state_uncertain": true, "completed_bytes": 1024}));
    assert_eq!(
        feed_line("session.operation", &write),
        "#12 16:00:01.000 hub cancelled 40 ms: cancelled, action check_target; \
         the target may have changed; check its state before going on"
    );
    let read = ended(json!({"code": "cancelled", "action": "stop",
        "target_state_uncertain": false}));
    assert_eq!(
        feed_line("session.operation", &read),
        "#12 16:00:01.000 hub cancelled 40 ms: cancelled, action stop"
    );
    // No reason or action, line ends at the duration
    let bare = ended(json!({"detail": "gone"}));
    assert_eq!(
        feed_line("session.operation", &bare),
        "#12 16:00:01.000 hub cancelled 40 ms"
    );
}

fn session_id(text: &str) -> SessionId {
    serde_json::from_value(json!(text)).unwrap()
}

/// Snapshot at an event seq with the named sessions, statuses minimal
fn snapshot(event_seq: u64, sessions: &[&str]) -> SessionSnapshot {
    let capabilities = json!({
        "debug": false, "flash": false, "hardware_breakpoints": false, "software_breakpoints": false,
        "watchpoints": false, "trace": false, "swd": false, "jtag": false, "attach_under_reset": false,
        "hardware_breakpoint_count": 0, "max_memory_block_bytes": 1024
    });
    let entries: Vec<Value> = sessions
        .iter()
        .map(|id| {
            json!({
                "status": {"session_id": id, "run_state": "halted", "target_epoch": 1},
                "capabilities": capabilities,
            })
        })
        .collect();
    serde_json::from_value(json!({
        "generated_at_ms": T, "sessions": entries, "event_seq": event_seq
    }))
    .unwrap()
}

/// Loss of count events, first to last
fn lost(count: u64, first: u64, last: u64) -> Lost {
    Lost {
        count,
        range: Some((first, last)),
    }
}

fn event(session: &str, event_seq: u64) -> Value {
    json!({"event_seq": event_seq, "session_id": session})
}

#[test]
fn the_loss_count_runs_from_the_last_event_received_to_the_new_snapshot() {
    let after_40 = || {
        let mut watched = Watched::new(None, &snapshot(10, &[]));
        assert!(watched.shows(&event(SESSION, 39)));
        assert!(watched.shows(&event(SESSION, 40)));
        watched
    };
    let hub_overflow = json!({"lost": {"first_event_seq": 41, "last_event_seq": 90},
        "sessions": [], "other_sessions": {"halts": {}, "recoveries": 0}});
    let client_overflow = json!({"first_lost_event_seq": 41});
    // opi-hub overflow, client overflow, stream end with no event
    for trigger in [Some(hub_overflow), Some(client_overflow), None] {
        let mut watched = after_40();
        if let Some(params) = &trigger {
            watched.shows(params);
        }
        assert_eq!(
            watched.subscribed_again(&snapshot(100, &[])),
            Some(lost(60, 41, 100)),
            "{trigger:?}"
        );
    }
    let none_lost = Some(Lost {
        count: 0,
        range: None,
    });
    assert_eq!(after_40().subscribed_again(&snapshot(40, &[])), none_lost);
    // A lower seq is a hub fault, counted 0
    assert_eq!(after_40().subscribed_again(&snapshot(30, &[])), none_lost);
}

#[test]
fn an_event_the_session_filter_hides_still_moves_the_loss_start() {
    let mut watched = Watched::new(Some(session_id(SESSION)), &snapshot(10, &[SESSION]));
    assert!(watched.shows(&event(SESSION, 35)));
    assert!(!watched.shows(&event(OTHER_SESSION, 40)));
    assert_eq!(
        watched.subscribed_again(&snapshot(100, &[SESSION])),
        Some(lost(60, 41, 100))
    );
}

#[test]
fn a_second_subscribe_counts_from_the_first_new_snapshot() {
    let mut watched = Watched::new(None, &snapshot(10, &[]));
    watched.subscribed_again(&snapshot(100, &[]));
    assert_eq!(
        watched.subscribed_again(&snapshot(130, &[])),
        Some(lost(30, 101, 130))
    );
}

#[test]
fn a_new_snapshot_without_the_watched_session_ends_the_watch() {
    let mut watched = Watched::new(Some(session_id(SESSION)), &snapshot(10, &[SESSION]));
    assert_eq!(
        watched.subscribed_again(&snapshot(100, &[OTHER_SESSION])),
        None
    );
}

#[test]
fn the_first_snapshot_starts_the_count_when_no_event_came() {
    let mut watched = Watched::new(None, &snapshot(10, &[]));
    assert_eq!(
        watched.subscribed_again(&snapshot(25, &[])),
        Some(lost(15, 11, 25))
    );
}

#[test]
fn the_loss_line_prints_the_count_and_the_range() {
    let sixty = lost(60, 41, 100);
    let none = Lost {
        count: 0,
        range: None,
    };
    assert_eq!(
        Feed::new(false).subscribed_again(sixty, T),
        ["-- 16:00:01.000 watch subscribed again: 60 event(s) lost (41-100)"]
    );
    assert_eq!(
        Feed::new(false).subscribed_again(none, T),
        ["-- 16:00:01.000 watch subscribed again: 0 event(s) lost"]
    );
    assert_eq!(
        Feed::new(true).subscribed_again(sixty, T),
        ["-------- -- 16:00:01.000 watch subscribed again: 60 event(s) lost (41-100)"]
    );
    assert_eq!(
        sixty.params(),
        json!({"lost": 60, "first_lost_event_seq": 41, "last_lost_event_seq": 100})
    );
    assert_eq!(
        none.params(),
        json!({"lost": 0, "first_lost_event_seq": null, "last_lost_event_seq": null})
    );
}
