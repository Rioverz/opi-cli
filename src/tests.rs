use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;

use opi_client::ClientError;
use opi_protocol::{
    DiscoveryRecord, ErrorAction, ErrorCode, ErrorOrigin, ErrorReason, FlashRegion, ForceApproval,
    HUB_LOG_FILE, HubBounds, Lenient, RpcErrorData, RunState,
};

use crate::confirm::{Confirm, Decision, ask_line, is_yes};
use crate::control::force_approval;
use crate::exit_codes::{self, Exit, TABLE};
use crate::life::{self, HUB_OUTPUT_LOG, ProcessInfo, START_TIME_SLACK, same_hub};
use crate::output::{Failure, OwnName, UNCERTAIN_WARNING, WARNING_PREFIX, error_name, output_tail};
use crate::remember::{FileError, Picking};
use crate::session::{Choice, choose, number_question, pick_number};
use crate::{Environment, FALLBACK_CLIENT_ID, client_id, commands, number, override_url};

pub(crate) mod access;
mod dial;
#[path = "../tests/common/golden.rs"]
mod golden;
mod skill;

use golden::golden;

/// Contract error codes with exit, same order as opi-protocol list
const CONTRACT_CODES: [(i32, &str, u8); 26] = [
    (-32700, "parse_error", 1),
    (-32600, "invalid_request", 1),
    (-32601, "method_not_found", 1),
    (-32602, "invalid_params", 2),
    (-32603, "internal_error", 1),
    (-32010, "transport_loss", 4),
    (-32011, "no_controller", 6),
    (-32012, "invalid_state", 5),
    (-32013, "unknown_target", 4),
    (-32014, "protocol_mismatch", 3),
    (-32015, "detection_failed", 4),
    (-32016, "command_outcome_unknown", 9),
    (-32017, "target_recovering", 5),
    (-32018, "target_recovery_failed", 5),
    (-32019, "flash_gate_rejected", 6),
    (-32021, "capability_unavailable", 5),
    (-32022, "operation_cancelled", 10),
    (-32023, "operation_timeout", 7),
    (-32024, "queue_full", 5),
    (-32025, "worker_crashed", 5),
    (-32027, "origin_rejected", 6),
    (-32028, "flash_reset_failed", 9),
    (-32029, "target_locked", 5),
    (-32030, "access_fault", 5),
    (-32031, "debug_units_exhausted", 5),
    (-32032, "forbidden", 6),
];

#[test]
fn the_exit_table_is_0_to_12_in_order_with_the_row_3_names() {
    let names: Vec<(u8, &str)> = TABLE
        .iter()
        .map(|(exit, name, _)| (exit.code(), *name))
        .collect();
    assert_eq!(
        names,
        [
            (0, "ok"),
            (1, "internal"),
            (2, "usage"),
            (3, "hub"),
            (4, "probe"),
            (5, "state"),
            (6, "control"),
            (7, "timeout"),
            (8, "verify_failed"),
            (9, "uncertain"),
            (10, "cancelled"),
            (11, "retry_safe"),
            (12, "firmware_failed"),
        ]
    );
    assert!(TABLE.iter().all(|(_, _, meaning)| !meaning.is_empty()));
}

#[test]
fn every_contract_code_is_known_to_this_build_and_maps_to_its_row_3_exit() {
    for (number, name, exit) in CONTRACT_CODES {
        let code = ErrorCode::from(number);
        assert_ne!(
            code,
            ErrorCode::Unknown(number),
            "{number} has no ErrorCode"
        );
        assert_eq!(error_name(code), name, "{number}");
        assert_eq!(exit_codes::for_error_code(code).code(), exit, "{name}");
    }
}

#[test]
fn a_code_this_build_does_not_know_exits_1() {
    let code = ErrorCode::from(-32099);
    assert_eq!(code, ErrorCode::Unknown(-32099));
    assert_eq!(exit_codes::for_error_code(code), Exit::Internal);
    assert_eq!(error_name(code), "unknown");
}

fn hub_error(code: ErrorCode, uncertain: Option<bool>) -> ClientError {
    ClientError::Hub {
        code,
        message: "m".to_owned(),
        data: Some(Box::new(RpcErrorData {
            code: Some("target_lost".to_owned()),
            target_state_uncertain: uncertain,
            action: Some(ErrorAction::ReplugProbe.into()),
            ..RpcErrorData::default()
        })),
        raw_data: None,
    }
}

#[test]
fn target_state_uncertain_in_the_data_exits_9_whatever_the_code() {
    let error = hub_error(ErrorCode::TransportLoss, Some(true));
    assert_eq!(exit_codes::for_client_error(&error), Exit::Uncertain);
    let error = hub_error(ErrorCode::TransportLoss, Some(false));
    assert_eq!(exit_codes::for_client_error(&error), Exit::Probe);
}

/// opi-hub error with typed data, every row member given
fn typed_error(
    code: ErrorCode,
    reason: &str,
    action: Option<Lenient<ErrorAction>>,
    uncertain: Option<bool>,
) -> ClientError {
    ClientError::Hub {
        code,
        message: "m".to_owned(),
        data: Some(Box::new(RpcErrorData {
            code: Some(reason.to_owned()),
            action,
            target_state_uncertain: uncertain,
            origin: Some(ErrorOrigin::Hub.into()),
            detail: Some("the probe is busy".to_owned()),
            ..RpcErrorData::default()
        })),
        raw_data: None,
    }
}

/// opi-hub error with data of its reason row, as opi-client builds it
fn reason_error(reason: ErrorReason) -> ClientError {
    ClientError::Hub {
        code: reason.code(),
        message: "m".to_owned(),
        data: Some(Box::new(reason.error_data(None, RpcErrorData::default()))),
        raw_data: None,
    }
}

fn raw_error(code: ErrorCode, raw: Option<serde_json::Value>) -> ClientError {
    ClientError::Hub {
        code,
        message: "m".to_owned(),
        data: None,
        raw_data: raw,
    }
}

#[test]
fn the_exit_of_a_hub_error_follows_its_action_and_flag() {
    let retry = Some(ErrorAction::Retry.into());
    let cases = [
        (
            typed_error(ErrorCode::InvalidState, "busy", retry.clone(), Some(true)),
            Exit::Uncertain,
        ),
        (
            typed_error(ErrorCode::InvalidState, "busy", retry.clone(), Some(false)),
            Exit::RetrySafe,
        ),
        (
            typed_error(
                ErrorCode::QueueFull,
                "queue_full",
                Some(ErrorAction::RetryLater.into()),
                Some(false),
            ),
            Exit::RetrySafe,
        ),
        (
            typed_error(ErrorCode::InvalidState, "busy", retry, None),
            Exit::Uncertain,
        ),
        (
            typed_error(ErrorCode::InvalidState, "busy", None, Some(false)),
            Exit::Uncertain,
        ),
        (raw_error(ErrorCode::InvalidState, None), Exit::Uncertain),
        (
            raw_error(
                ErrorCode::InvalidState,
                Some(serde_json::json!({"code": "x"})),
            ),
            Exit::Uncertain,
        ),
        (
            typed_error(
                ErrorCode::InvalidState,
                "busy",
                Some(Lenient::Unknown("later".to_owned())),
                Some(false),
            ),
            Exit::State,
        ),
        (
            typed_error(
                ErrorCode::OperationCancelled,
                "cancelled",
                Some(ErrorAction::Stop.into()),
                Some(false),
            ),
            Exit::Cancelled,
        ),
        (
            typed_error(
                ErrorCode::OperationCancelled,
                "cancelled",
                Some(ErrorAction::CheckTarget.into()),
                Some(true),
            ),
            Exit::Uncertain,
        ),
        (raw_error(ErrorCode::OriginRejected, None), Exit::Uncertain),
        (reason_error(ErrorReason::OriginRejected), Exit::Control),
        (
            raw_error(
                ErrorCode::OriginRejected,
                Some(serde_json::json!({"code": "origin_rejected"})),
            ),
            Exit::Uncertain,
        ),
        (
            typed_error(
                ErrorCode::OriginRejected,
                "origin_rejected",
                Some(ErrorAction::Stop.into()),
                Some(false),
            ),
            Exit::Control,
        ),
        (
            typed_error(
                ErrorCode::OriginRejected,
                "origin_rejected",
                Some(ErrorAction::Stop.into()),
                Some(true),
            ),
            Exit::Uncertain,
        ),
    ];
    for (index, (error, exit)) in cases.iter().enumerate() {
        assert_eq!(
            exit_codes::for_client_error(error),
            *exit,
            "case {index}: {error:?}"
        );
    }
}

/// One of each client error the hub did not answer
fn client_side_errors() -> [ClientError; 5] {
    [
        ClientError::Closed,
        ClientError::Timeout,
        ClientError::Transport(Arc::new(std::io::Error::other("refused"))),
        hub_stopped(),
        ClientError::Incompatible {
            api_version: "9.0".to_owned(),
            min_client_api_version: "9.0".to_owned(),
        },
    ]
}

#[test]
fn a_client_side_failure_never_exits_11() {
    for error in client_side_errors() {
        assert_ne!(
            exit_codes::for_client_error(&error),
            Exit::RetrySafe,
            "{error}"
        );
    }
}

/// Print one failure, stdout and stderr as text
fn printed(json: bool, failure: Failure) -> (String, String) {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    crate::output::print(json, Err(failure), &mut stdout, &mut stderr);
    (
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

#[test]
fn the_json_error_lifts_the_hub_data_members_and_keeps_the_data() {
    let error = typed_error(
        ErrorCode::InvalidState,
        "busy",
        Some(ErrorAction::Retry.into()),
        Some(false),
    );
    let sent = match &error {
        ClientError::Hub { data, .. } => serde_json::to_value(data).unwrap(),
        _ => unreachable!(),
    };
    let (stdout, _) = printed(true, Failure::client(&error));
    let document: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let error = &document["error"];
    assert_eq!(error["data"], sent, "{document}");
    assert_eq!(error["reason"], "busy", "{document}");
    assert_eq!(error["action"], "retry", "{document}");
    assert_eq!(error["target_state_uncertain"], false, "{document}");
    assert_eq!(error["origin"], "hub", "{document}");
    assert_eq!(error["detail"], "the probe is busy", "{document}");
    assert_eq!(error["reason"], sent["code"], "{document}");
    for name in ["action", "target_state_uncertain", "origin", "detail"] {
        assert_eq!(error[name], sent[name], "{name}: {document}");
    }
}

#[test]
fn hub_data_with_a_member_that_does_not_read_is_printed_as_sent_with_its_view() {
    let sent = serde_json::json!({"code": "target_lost", "action": "check_target",
        "target_state_uncertain": true, "origin": "hub", "detail": "no answer",
        "warnings": ["a", 7], "later_member": {"n": 1}});
    let (read, dropped) = RpcErrorData::read_lenient(&sent).unwrap();
    assert!(dropped);
    let error = ClientError::Hub {
        code: ErrorCode::TransportLoss,
        message: "m".to_owned(),
        data: Some(Box::new(read)),
        raw_data: Some(sent.clone()),
    };
    let (stdout, stderr) = printed(true, Failure::client(&error));
    let document: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let error = &document["error"];
    assert_eq!(error["data"], sent, "{document}");
    assert_eq!(error["reason"], sent["code"], "{document}");
    for name in ["action", "target_state_uncertain", "origin", "detail"] {
        assert_eq!(error[name], sent[name], "{name}: {document}");
    }
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines[1..],
        [
            "opi: reason target_lost, action check_target",
            "opi: warning: the target may have changed; check its state before going on",
            "opi: warning: a",
        ],
        "{stderr}"
    );
}

#[test]
fn data_of_an_own_failure_is_not_read_as_hub_data() {
    // Same member names as hub data, but the failure is opi's own
    let own = serde_json::json!({"code": "target_lost", "action": "retry",
        "target_state_uncertain": true, "origin": "hub", "detail": "no answer"});
    let failure = Failure::setup("doctor", "m".to_owned(), own.clone(), String::new());
    let (stdout, _) = printed(true, failure);
    let document: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let error = &document["error"];
    assert_eq!(error["data"], own, "{document}");
    assert_eq!(error["action"], "fix_setup", "{document}");
    for name in ["reason", "target_state_uncertain", "origin", "detail"] {
        assert!(error[name].is_null(), "{name}: {document}");
    }
}

#[test]
fn raw_hub_data_and_a_local_failure_give_the_five_members_null() {
    // Raw data is data that does not read as the typed data
    let raw = serde_json::json!({"code": 7});
    let text = serde_json::json!("not data");
    let list = serde_json::json!(["not data", 7]);
    for (failure, data) in [
        (
            Failure::client(&raw_error(ErrorCode::InvalidState, Some(raw.clone()))),
            raw,
        ),
        (
            Failure::client(&raw_error(ErrorCode::InvalidState, Some(text.clone()))),
            text,
        ),
        (
            Failure::client(&raw_error(ErrorCode::InvalidState, Some(list.clone()))),
            list,
        ),
        (Failure::hub_not_running(), serde_json::Value::Null),
    ] {
        let (stdout, _) = printed(true, failure);
        let document: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let error = &document["error"];
        assert_eq!(error["data"], data, "{document}");
        for name in [
            "reason",
            "action",
            "target_state_uncertain",
            "origin",
            "detail",
        ] {
            assert!(
                error.get(name).is_some_and(serde_json::Value::is_null),
                "{name}: {document}"
            );
        }
    }
}

#[test]
fn text_mode_names_reason_and_action_and_warns_only_when_the_target_may_have_changed() {
    let retry = || Some(ErrorAction::Retry.into());
    let (_, settled) = printed(
        false,
        Failure::client(&typed_error(
            ErrorCode::InvalidState,
            "busy",
            retry(),
            Some(false),
        )),
    );
    let lines: Vec<&str> = settled.lines().collect();
    assert_eq!(lines.len(), 2, "{settled}");
    assert!(lines[0].starts_with("opi: error: "), "{settled}");
    assert_eq!(lines[1], "opi: reason busy, action retry");

    let (_, uncertain) = printed(
        false,
        Failure::client(&typed_error(
            ErrorCode::InvalidState,
            "busy",
            retry(),
            Some(true),
        )),
    );
    let lines: Vec<&str> = uncertain.lines().collect();
    assert_eq!(
        lines[1..],
        [
            "opi: reason busy, action retry",
            "opi: warning: the target may have changed; check its state before going on",
        ],
        "{uncertain}"
    );
}

#[test]
fn a_verify_failed_result_prints_each_hub_warning_after_the_error_in_both_modes() {
    let result = serde_json::json!({"outcome": "verify_failed", "operation_id": 1,
                                    "warnings": ["a", 7, "b"]});
    for json in [false, true] {
        let (stdout, stderr) = printed(json, Failure::flash_outcome(result.clone()));
        let lines: Vec<&str> = stderr.lines().collect();
        assert!(lines[0].starts_with("opi: error: "), "{stderr}");
        assert_eq!(
            lines[1..],
            ["opi: warning: a", "opi: warning: b"],
            "{stderr}"
        );
        if json {
            let document: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
            assert_eq!(document["error"]["data"]["warnings"], result["warnings"]);
        }
    }
}

#[test]
fn a_reset_failure_prints_its_warnings_after_the_target_warning_in_both_modes() {
    let error = |warnings: Option<Vec<String>>| ClientError::Hub {
        code: ErrorCode::FlashResetFailed,
        message: "m".to_owned(),
        data: Some(Box::new(RpcErrorData {
            code: Some("flash_reset_failed".to_owned()),
            target_state_uncertain: Some(true),
            warnings,
            ..RpcErrorData::default()
        })),
        raw_data: None,
    };
    let uncertain = "opi: warning: the target may have changed; check its state before going on";
    for json in [false, true] {
        let (stdout, stderr) = printed(
            json,
            Failure::client(&error(Some(vec!["a".into(), "b".into()]))),
        );
        let lines: Vec<&str> = stderr.lines().collect();
        assert!(lines[0].starts_with("opi: error: "), "{stderr}");
        assert_eq!(
            lines[1..],
            [uncertain, "opi: warning: a", "opi: warning: b"],
            "{stderr}"
        );
        if json {
            let document: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
            assert_eq!(
                document["error"]["data"]["warnings"],
                serde_json::json!(["a", "b"])
            );
        }
        for warnings in [None, Some(Vec::new())] {
            let (_, stderr) = printed(json, Failure::client(&error(warnings)));
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(lines[1..], [uncertain], "{stderr}");
        }
    }
}

#[test]
fn a_failure_of_the_connection_exits_3_and_the_client_deadline_7() {
    let transport = ClientError::Transport(Arc::new(std::io::Error::other("refused")));
    for error in [
        transport,
        ClientError::Closed,
        ClientError::Incompatible {
            api_version: "9.0".to_owned(),
            min_client_api_version: "9.0".to_owned(),
        },
    ] {
        assert_eq!(exit_codes::for_client_error(&error), Exit::Hub, "{error}");
    }
    assert_eq!(
        exit_codes::for_client_error(&ClientError::Timeout),
        Exit::Timeout
    );
}

#[test]
fn a_connect_that_times_out_is_hub_unreachable_and_exits_3() {
    let failure = Failure::connect("ws://127.0.0.1:1", &ClientError::Timeout);
    assert_eq!(failure.exit, Exit::Hub);
    assert_eq!(failure.name(), "hub_unreachable");
    assert_eq!(failure.code, None);
    assert!(
        failure
            .message
            .starts_with("no opi-hub answers at ws://127.0.0.1:1"),
        "{}",
        failure.message
    );
}

#[test]
fn the_override_is_the_flag_then_opi_hub_url_and_neither_leaves_the_discovery_file() {
    let environment = Environment {
        hub_url: Some("wss://env".to_owned()),
        ..Environment::default()
    };
    assert_eq!(
        override_url(Some("wss://flag"), &environment).as_deref(),
        Some("wss://flag")
    );
    assert_eq!(
        override_url(None, &environment).as_deref(),
        Some("wss://env")
    );
    // Blank flag returned as given, execute refuses it first
    assert_eq!(override_url(Some(" "), &environment).as_deref(), Some(" "));
    assert_eq!(override_url(None, &Environment::default()), None);
    for blank in ["", "  "] {
        let blank = Environment {
            hub_url: Some(blank.to_owned()),
            ..Environment::default()
        };
        assert_eq!(override_url(None, &blank), None);
    }
    // No hub message names every way to get one
    let failure = Failure::hub_not_running();
    assert_eq!(failure.exit, Exit::Hub);
    for way in ["opi hub start", "--hub", "OPI_HUB_URL"] {
        assert!(failure.message.contains(way), "{}", failure.message);
    }
}

#[test]
fn the_contracts_list_of_codes_is_the_one_this_build_maps() {
    let numbers: Vec<i32> = ErrorCode::ALL.iter().map(|code| code.code()).collect();
    let expected: Vec<i32> = CONTRACT_CODES
        .iter()
        .map(|(number, _, _)| *number)
        .collect();
    assert_eq!(numbers, expected);
}

#[test]
fn the_hub_data_dir_is_the_run_dir_and_its_logs_folder() {
    let mut vars = BTreeMap::new();
    vars.insert("OPI_HUB_DATA_DIR".to_owned(), OsString::from("C:/hub-data"));
    let environment = Environment {
        vars,
        ..Environment::default()
    };
    let paths = life::hub_paths(&environment).unwrap();
    assert!(paths.run_dir.ends_with("hub-data"), "{paths:?}");
    assert!(paths.log_dir.ends_with("hub-data/logs"), "{paths:?}");
    assert!(paths.run_dir.is_absolute());
    // Empty variable is unset, no per-user variables and no directory
    let mut vars = BTreeMap::new();
    vars.insert("OPI_HUB_DATA_DIR".to_owned(), OsString::new());
    let environment = Environment {
        vars,
        ..Environment::default()
    };
    let failure = life::hub_paths(&environment).unwrap_err();
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Hub, "no_user_directory")
    );
}

#[test]
fn opi_hub_is_the_one_next_to_opi_then_the_first_on_path() {
    let name = format!("opi-hub{}", std::env::consts::EXE_SUFFIX);
    let root = tempfile::tempdir().unwrap();
    let [beside, first, second, empty] =
        ["beside", "first", "second", "empty"].map(|dir| root.path().join(dir));
    for dir in [&beside, &first, &second, &empty] {
        std::fs::create_dir(dir).unwrap();
    }
    for dir in [&beside, &first, &second] {
        std::fs::write(dir.join(&name), b"").unwrap();
    }
    let path = std::env::join_paths([&empty, &first, &second]).unwrap();
    assert_eq!(
        life::hub_program(Some(&beside), Some(&path)),
        Some(beside.join(&name))
    );
    assert_eq!(
        life::hub_program(Some(&empty), Some(&path)),
        Some(first.join(&name))
    );
    assert_eq!(life::hub_program(Some(&empty), None), None);
}

// Windows path variable is Path, names ignore case
#[cfg(windows)]
#[test]
fn on_windows_opi_hub_is_found_on_a_path_spelled_path() {
    let dir = tempfile::tempdir().unwrap();
    let hub = dir.path().join("opi-hub.exe");
    std::fs::write(&hub, b"").unwrap();
    let mut vars = BTreeMap::new();
    vars.insert("Path".to_owned(), OsString::from(dir.path()));
    let environment = Environment {
        vars,
        ..Environment::default()
    };
    assert_eq!(life::find_hub(&environment), Some(hub));
}

#[cfg(windows)]
#[test]
fn on_windows_the_hub_data_dir_is_read_in_any_case() {
    let mut vars = BTreeMap::new();
    vars.insert("Opi_Hub_Data_Dir".to_owned(), OsString::from("C:/hub-data"));
    let environment = Environment {
        vars,
        ..Environment::default()
    };
    let paths = life::hub_paths(&environment).unwrap();
    assert!(paths.run_dir.ends_with("hub-data"), "{paths:?}");
}

#[test]
fn a_yes_is_go_a_terminal_asks_and_neither_refuses() {
    let confirm = |yes, interactive| Confirm { yes, interactive }.decision();
    assert_eq!(confirm(true, false), Decision::Go);
    assert_eq!(confirm(true, true), Decision::Go);
    assert_eq!(confirm(false, true), Decision::Ask);
    assert_eq!(confirm(false, false), Decision::Refuse);
    for line in ["y\n", "Y", " yes \r\n", "YES"] {
        assert!(is_yes(line), "{line:?}");
    }
    for line in ["", "\n", "n", "no", "yess", "ja"] {
        assert!(!is_yes(line), "{line:?}");
    }
    let failure = Failure::confirmation_needed("1 session is open");
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Usage, "confirmation_needed")
    );
    assert!(failure.message.contains("--yes"), "{}", failure.message);
    assert_eq!(Failure::not_confirmed().exit, Exit::Usage);
}

// Force sends interactive only when a person was asked and said yes
// --yes is unattended with or without a terminal
#[test]
fn a_force_is_interactive_only_when_asked_and_unattended_with_yes() {
    let approval =
        |yes, interactive| force_approval(Confirm { yes, interactive }.decision() == Decision::Ask);
    assert_eq!(approval(true, true), ForceApproval::Unattended);
    assert_eq!(approval(true, false), ForceApproval::Unattended);
    assert_eq!(approval(false, true), ForceApproval::Interactive);
}

fn record(pid: u32, started_at_ms: u64) -> DiscoveryRecord {
    DiscoveryRecord {
        pid,
        endpoint: "ws://127.0.0.1:8391".to_owned(),
        api_version: "0.1.0".to_owned(),
        started_at_ms,
    }
}

/// Recorded hub start in ms, for the process checks
const HUB_STARTED_AT: u64 = 1_761_000_000_000;
/// Process start in s, 1 s past the slack after the recorded start
const LATE_START_S: u64 = HUB_STARTED_AT / 1000 + START_TIME_SLACK.as_secs() + 1;

/// Process as read: name and start time in seconds
fn process(name: &str, start_time_s: u64) -> ProcessInfo {
    ProcessInfo {
        name: name.to_owned(),
        start_time_s,
    }
}

#[test]
fn force_ends_only_an_opi_hub_that_started_when_its_record_says() {
    let started_at = HUB_STARTED_AT;
    let record = record(42, started_at);
    for name in ["opi-hub.exe", "OPI-HUB.EXE", "opi-hub"] {
        assert_eq!(
            same_hub(&record, &process(name, started_at / 1000)),
            Ok(()),
            "{name}"
        );
    }
    // OS start time in whole seconds, just before main
    assert_eq!(
        same_hub(&record, &process("opi-hub.exe", started_at / 1000 - 1)),
        Ok(())
    );
    for name in ["opi.exe", "opi-hub-old.exe", "notepad.exe"] {
        let refused = same_hub(&record, &process(name, started_at / 1000)).unwrap_err();
        assert!(refused.contains("not opi-hub"), "{refused}");
    }
    let slack = START_TIME_SLACK.as_secs();
    for start in [started_at / 1000 - slack - 2, LATE_START_S] {
        let refused = same_hub(&record, &process("opi-hub.exe", start)).unwrap_err();
        assert!(refused.contains(" ms, but the record says "), "{refused}");
    }
    let failure = Failure::not_the_hub("pid 42 is opi.exe, not opi-hub");
    assert_eq!((failure.exit, failure.name()), (Exit::Hub, "not_the_hub"));
}

/// Recorded pid read again: gone, another process, or the hub
#[test]
fn the_recorded_pid_read_again_is_gone_another_process_or_the_hub() {
    let started_at = HUB_STARTED_AT;
    let record = record(42, started_at);
    assert!(matches!(life::recorded_hub(&record, None), Ok(false)));
    for other in [
        Some(process("notepad.exe", started_at / 1000)),
        Some(process("opi-hub.exe", LATE_START_S)),
    ] {
        let failure = life::recorded_hub(&record, other).unwrap_err();
        assert_eq!((failure.exit, failure.name()), (Exit::Hub, "not_the_hub"));
    }
    assert!(matches!(
        life::recorded_hub(&record, Some(process("opi-hub.exe", started_at / 1000))),
        Ok(true)
    ));
}

/// Stop wait is the hub stop bound plus the exit margin
#[test]
fn the_stop_wait_is_the_hubs_stop_bound_plus_the_exit_margin() {
    assert_eq!(
        life::hub_stop_wait(),
        HubBounds::FROZEN.stop_bound() + life::STOP_EXIT_MARGIN
    );
    assert_eq!(life::STOP_EXIT_MARGIN, Duration::from_secs(1));
    assert!(life::hub_stop_wait() > Duration::from_secs(10));
}

/// Kill and stop paths name their own wait, to the tenth
#[test]
fn a_hub_past_its_stop_or_kill_wait_names_the_wait_to_the_tenth() {
    let log_dir = Path::new("C:/hub-data/logs");
    let killed = Failure::still_running("ws://127.0.0.1:8391", log_dir, life::HUB_KILL_WAIT);
    assert!(
        killed.message.contains("still runs after 1.0 s."),
        "{}",
        killed.message
    );
    let stop = life::hub_stop_wait();
    let stopped = Failure::record_left("ws://127.0.0.1:8391", log_dir, stop);
    let named = format!(
        "has not removed its record after {:.1} s.",
        stop.as_secs_f64()
    );
    assert!(stopped.message.contains(&named), "{}", stopped.message);
    assert!(
        !stopped.message.contains("still runs"),
        "{}",
        stopped.message
    );
    let half = Failure::still_running(
        "ws://127.0.0.1:8391",
        log_dir,
        Duration::from_millis(24_500),
    );
    assert!(
        half.message.contains("still runs after 24.5 s."),
        "{}",
        half.message
    );
    for failure in [&killed, &stopped] {
        assert_eq!(
            (failure.exit, failure.name()),
            (Exit::Hub, "hub_still_running")
        );
    }
}

/// Kill sent names its wait, kill not sent names the pid, no wait
#[test]
fn a_hub_left_after_its_kill_names_the_wait_or_the_kill_not_sent() {
    let log_dir = Path::new("C:/hub-data/logs");
    let hub = record(7, 0);
    let waited = life::kill_left(true, &hub, log_dir);
    assert!(
        waited.message.contains("still runs after 1.0 s."),
        "{}",
        waited.message
    );
    let not_sent = life::kill_left(false, &hub, log_dir);
    assert!(
        not_sent
            .message
            .contains("the kill of pid 7 could not be sent."),
        "{}",
        not_sent.message
    );
    assert!(!not_sent.message.contains("after"), "{}", not_sent.message);
    assert!(!not_sent.message.contains(" s."), "{}", not_sent.message);
    for failure in [&waited, &not_sent] {
        assert_eq!(
            (failure.exit, failure.name()),
            (Exit::Hub, "hub_still_running")
        );
    }
}

#[test]
fn every_failure_to_get_a_hub_exits_3_and_a_start_failure_names_the_log() {
    let log_dir = Path::new("C:/hub-data/logs");
    let io = std::io::Error::other("denied");
    for failure in [
        Failure::hub_not_running(),
        Failure::not_answering(
            Path::new("C:/hub-data/endpoint.json"),
            &record(7, 0),
            "opi-hub did not answer in time",
        ),
        Failure::hub_program_not_found(),
        Failure::cannot_start(Path::new("C:/bin/opi-hub.exe"), &io),
        Failure::still_starting(log_dir),
        Failure::hub_exited("exit code: 1", log_dir, ""),
        Failure::still_running("ws://127.0.0.1:8391", log_dir, life::hub_stop_wait()),
        Failure::record_left("ws://127.0.0.1:8391", log_dir, life::hub_stop_wait()),
        Failure::kill_not_sent("ws://127.0.0.1:8391", 7, log_dir),
        Failure::no_record(Path::new("C:/hub-data/endpoint.json")),
    ] {
        assert_eq!(failure.exit, Exit::Hub, "{}", failure.name());
        assert_eq!(failure.code, None, "{}", failure.name());
    }
    for failure in [
        Failure::still_starting(log_dir),
        Failure::hub_exited("exit code: 1", log_dir, ""),
        Failure::still_running("ws://127.0.0.1:8391", log_dir, life::HUB_KILL_WAIT),
        Failure::record_left("ws://127.0.0.1:8391", log_dir, life::hub_stop_wait()),
        Failure::kill_not_sent("ws://127.0.0.1:8391", 7, log_dir),
    ] {
        let log = log_dir.join(HUB_OUTPUT_LOG).display().to_string();
        assert!(failure.message.contains(&log), "{}", failure.message);
    }
    assert!(
        Failure::still_starting(log_dir)
            .message
            .contains("still starting")
    );
}

#[test]
fn a_hub_that_exits_before_it_answers_shows_its_last_output_lines() {
    let log_dir = Path::new("C:/hub-data/logs");
    let cause = "opi-hub: target catalog did not load: C:/hub-data/catalog-lock.json: missing";
    let failure = Failure::hub_exited(
        "exit code: 1",
        log_dir,
        &format!("opi-hub: warning: first\r\n{cause}\r\n\r\n  \n"),
    );
    assert_eq!(
        failure.message,
        format!(
            "opi-hub exited (exit code: 1) before it answered. Its last output: \
             opi-hub: warning: first; {cause}. Its log: {} and {}",
            log_dir.join(HUB_LOG_FILE).display(),
            log_dir.join(HUB_OUTPUT_LOG).display()
        )
    );
    // A cut last line keeps its marker in the message
    let long = Failure::hub_exited("exit code: 1", log_dir, &"x".repeat(300));
    assert!(
        long.message
            .contains(&format!("{}... Its log: ", "x".repeat(200))),
        "{}",
        long.message
    );
    // No output, the message is as before
    for output in ["", " \n\r\n"] {
        let silent = Failure::hub_exited("exit code: 1", log_dir, output);
        assert!(
            silent
                .message
                .starts_with("opi-hub exited (exit code: 1) before it answered. Its log: "),
            "{}",
            silent.message
        );
    }
}

#[test]
fn hub_output_shown_is_the_last_three_lines_each_cut_to_200_characters() {
    let long = "é".repeat(250);
    let tail = output_tail(&format!("one\ntwo\nthree\n{long}\n")).unwrap();
    assert_eq!(tail, format!("two; three; {}...", "é".repeat(200)));
    assert_eq!(output_tail("only.\n").as_deref(), Some("only."));
    assert_eq!(output_tail("\n \r\n"), None);
}

#[test]
fn hub_output_read_back_is_only_what_was_written_after_the_offset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(HUB_OUTPUT_LOG);
    std::fs::write(&path, "opi-hub: old failure\n").unwrap();
    let offset = std::fs::metadata(&path).unwrap().len();
    assert_eq!(life::output_since(&path, offset), "");
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut file, b"opi-hub: new failure\n").unwrap();
    assert_eq!(life::output_since(&path, offset), "opi-hub: new failure\n");
    // Past the byte bound the cut first line is dropped
    let big = format!("{}\nopi-hub: last\n", "x".repeat(8192));
    std::fs::write(&path, &big).unwrap();
    assert_eq!(life::output_since(&path, 0), "opi-hub: last\n");
    assert_eq!(life::output_since(&dir.path().join("missing.log"), 0), "");
}

#[test]
fn the_client_id_is_name_then_opi_client_id_then_the_user_then_opi_cli() {
    let full = Environment {
        client_id: Some("from-env".to_owned()),
        user: Some("alice".to_owned()),
        ..Environment::default()
    };
    assert_eq!(client_id(Some("flag"), &full), "flag");
    assert_eq!(client_id(None, &full), "from-env");
    let user_only = Environment {
        user: Some("alice".to_owned()),
        ..Environment::default()
    };
    assert_eq!(client_id(Some(""), &user_only), "alice");
    let blank = Environment {
        client_id: Some("  ".to_owned()),
        user: Some(String::new()),
        ..Environment::default()
    };
    assert_eq!(client_id(None, &blank), FALLBACK_CLIENT_ID);
}

#[test]
fn docs_exit_codes_is_generated_from_the_table() {
    golden("docs/exit-codes.md", &exit_codes::markdown_table());
}

#[test]
fn own_names_in_code_are_the_errors_golden_keys() {
    let golden: serde_json::Map<String, serde_json::Value> = serde_json::from_str(include_str!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/errors.json")
    ))
    .unwrap();
    let in_code: BTreeSet<&str> = OwnName::ALL.iter().copied().map(OwnName::as_str).collect();
    let in_golden: BTreeSet<&str> = golden.keys().map(String::as_str).collect();
    assert_eq!(
        (
            in_code.difference(&in_golden).collect::<Vec<_>>(),
            in_golden.difference(&in_code).collect::<Vec<_>>()
        ),
        (Vec::new(), Vec::new()),
        "(in OwnName, not in errors.json), (in errors.json, not in OwnName)"
    );
}

#[test]
fn an_internal_fault_exits_1_named_internal() {
    let failure = Failure::internal("fault".to_owned());
    assert_eq!((failure.exit.code(), failure.name()), (1, "internal"));
}

#[test]
fn docs_commands_is_generated_from_the_clap_tree() {
    let mut text = String::from(
        "# opi commands\n\nGenerated from `src/commands.rs`; do not edit by hand.\n\n",
    );
    for path in commands::command_paths() {
        // Write to String cannot fail
        let _ = writeln!(text, "- `{path}`");
    }
    text.push_str(
        "\n## Advanced options\n\nHidden from `opi --help`; every command takes them.\n\n",
    );
    for (flag, help) in commands::advanced_options() {
        // Write to String cannot fail
        let _ = writeln!(text, "- `{flag}`: {help}");
    }
    text.push_str(crate::feed::DOC);
    golden("docs/commands.md", &text);
}

#[test]
fn docs_report_words_is_generated_from_the_enum() {
    let mut text = String::from(
        "# opi report words\n\nGenerated from `src/diagnostics.rs` (`Missing`); do not edit by hand.\n\n\
         | Word | Meaning |\n|---|---|\n",
    );
    for (word, meaning) in crate::diagnostics::report_words() {
        // Write to String cannot fail
        let _ = writeln!(text, "| `{word}` | {meaning} |");
    }
    golden("docs/report-words.md", &text);
}

#[test]
fn the_clap_tree_is_consistent() {
    <commands::Cli as clap::CommandFactory>::command().debug_assert();
}

/// Changing call exits, lost link 9, deadline 7, both flagged
#[test]
fn a_changing_call_whose_connection_fails_exits_9() {
    let refused = ClientError::Transport(Arc::new(std::io::Error::other("reset")));
    for error in [refused, ClientError::Closed] {
        let failure = Failure::changing(&error);
        assert_eq!(failure.exit, Exit::Uncertain, "{error}");
        assert_eq!(failure.name(), "outcome_unknown");
        assert!(failure.message.contains("opi session list"), "{failure:?}");
        assert_eq!(uncertain_flag(failure), true, "{error}");
        assert_eq!(Failure::client(&error).exit, Exit::Hub, "a read keeps 3");
    }
    let failure = Failure::changing(&ClientError::Timeout);
    assert_eq!((failure.exit, failure.name()), (Exit::Timeout, "timeout"));
    let (_, stderr) = printed(false, Failure::changing(&ClientError::Timeout));
    let warning = format!("{WARNING_PREFIX}{UNCERTAIN_WARNING}");
    assert_eq!(stderr.lines().last(), Some(warning.as_str()), "{stderr}");
    assert_eq!(uncertain_flag(failure), true);
    let read = Failure::client(&ClientError::Timeout);
    assert_eq!(uncertain_flag(read), serde_json::Value::Null);
    // opi-hub error keeps the hub flag
    let refused = typed_error(ErrorCode::InvalidState, "busy", None, Some(false));
    assert_eq!(uncertain_flag(Failure::changing(&refused)), false);
    // Only opi-client fault is bad result, never its text
    let text_only = ClientError::Transport(Arc::new(std::io::Error::other(
        "the session.detach result does not read: missing field `outcome`",
    )));
    let failure = Failure::changing(&text_only);
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Uncertain, "outcome_unknown")
    );
    let failure = Failure::client(&text_only);
    assert_eq!((failure.exit, failure.name()), (Exit::Hub, "transport"));
}

/// Flag of the JSON error a failure prints
fn uncertain_flag(failure: Failure) -> serde_json::Value {
    let (stdout, _) = printed(true, failure);
    let document: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    document["error"]["target_state_uncertain"].clone()
}

/// Flash cut with its outcome unknown exits 9 flagged
#[test]
fn a_flash_unknown_failure_is_exit_9_flagged_uncertain() {
    let failure = Failure::flash_unknown("cut");
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Uncertain, "outcome_unknown")
    );
    assert!(failure.message.starts_with("cut; "), "{failure:?}");
    assert_eq!(uncertain_flag(failure), true);
    let lost = Failure::changing(&ClientError::Closed);
    assert_eq!(uncertain_flag(lost.uncertain()), true);
    let lost = Failure::changing(&ClientError::Closed);
    assert_eq!(uncertain_flag(lost), true);
}

/// Parser caps a write at 16384 bytes, no Windows line fits 32770 digits
#[test]
fn the_byte_parser_takes_16384_bytes_and_refuses_16385() {
    let cap = opi_protocol::MAX_MEMORY_BLOCK_BYTES;
    assert_eq!(cap, 16384);
    let taken = number::bytes(&"a5".repeat(cap)).unwrap();
    assert_eq!(taken.0, vec![0xa5; cap]);
    let refused = number::bytes(&"a5".repeat(cap + 1)).unwrap_err();
    assert!(refused.contains("16385"), "{refused}");
    assert_eq!(
        number::bytes("DEadbe0f").unwrap().0,
        [0xde, 0xad, 0xbe, 0x0f]
    );
    for bad in ["", "a", "abc", "zz", "+f", "0xdead", "de ad"] {
        assert!(number::bytes(bad).is_err(), "{bad:?}");
    }
    let words = ["opi", "mem", "write", "0x20000000"];
    let error =
        commands::Cli::try_parse_from(words.iter().copied().chain(["a5".repeat(cap + 1).as_str()]))
            .unwrap_err();
    assert_eq!(error.exit_code(), 2, "{error}");
}

/// Numbers are decimal or 0x hex, length 1 to 16384 bytes
#[test]
fn numbers_are_decimal_or_0x_hex_and_a_length_is_1_to_16384() {
    assert_eq!(number::u64_value("4096"), Ok(4096));
    assert_eq!(number::u64_value("0x20000000"), Ok(0x2000_0000));
    assert_eq!(number::u64_value("0XFFFFFFFFFFFFFFFF"), Ok(u64::MAX));
    for bad in [
        "",
        "0x",
        "+1",
        "-1",
        "0x+1",
        "1_000",
        "0x10000000000000000",
        "ten",
    ] {
        assert!(number::u64_value(bad).is_err(), "{bad:?}");
    }
    assert_eq!(number::length("1"), Ok(1));
    assert_eq!(number::length("0x4000"), Ok(16384));
    for bad in ["0", "16385"] {
        assert!(number::length(bad).is_err(), "{bad}");
        let error =
            commands::Cli::try_parse_from(["opi", "mem", "read", "0x20000000", bad]).unwrap_err();
        assert_eq!(error.exit_code(), 2, "{error}");
    }
}

/// Image format from flag, else extension, unknown exits 2
#[test]
fn the_image_format_comes_from_the_flag_else_the_extension() {
    use crate::commands::ImageFormatArg;
    use opi_protocol::ImageFormat;
    for (file, format) in [
        ("app.elf", ImageFormat::Elf),
        ("app.HEX", ImageFormat::Hex),
        ("dir.v2/app.bin", ImageFormat::Raw),
    ] {
        assert_eq!(
            crate::flash::format(Path::new(file), None).ok(),
            Some(format)
        );
    }
    for file in ["app.txt", "app", "app.bin.gz"] {
        let refused = crate::flash::format(Path::new(file), None).unwrap_err();
        assert_eq!(refused.exit, Exit::Usage, "{file}");
    }
    assert_eq!(
        crate::flash::format(Path::new("app.txt"), Some(ImageFormatArg::Hex)).ok(),
        Some(ImageFormat::Hex)
    );
}

/// Verify failure exits 8 with result as data
#[test]
fn a_verify_failed_flash_exits_8_with_the_result() {
    let result = serde_json::json!({"operation_id": 3, "outcome": "verify_failed"});
    let verify = Failure::flash_outcome(result.clone());
    assert_eq!(
        (verify.exit, verify.name()),
        (Exit::VerifyFailed, "verify_failed")
    );
    assert_eq!(verify.exit.code(), 8);
    assert_eq!(verify.data, Some(result));
}

#[test]
fn a_doctor_finding_of_a_kind_this_build_never_saw_prints_as_sent() {
    let sent = serde_json::json!({"findings": [
        {"kind": "ok", "message": "1 probe(s) available: a"},
        {"kind": "firmware_too_old", "message": "Update the probe.", "hint": "v2"},
    ], "checked_ms": 12});
    let result: crate::hub::DoctorResult = serde_json::from_value(sent.clone()).unwrap();
    assert_eq!(
        crate::hub::doctor_text(&result),
        "ok: 1 probe(s) available: a\nfirmware_too_old: Update the probe.\n"
    );
    // JSON prints result as sent, unknown members included
    assert_eq!(Failure::encode(&result).unwrap(), sent);
}

#[test]
fn a_holder_of_a_kind_this_build_never_saw_prints_it_as_sent() {
    let owner = |kind: serde_json::Value| -> opi_protocol::ControlOwner {
        let mut sent =
            serde_json::json!({"role": "controller", "connection_id": 3, "client_id": "bench"});
        if !kind.is_null() {
            sent["kind"] = kind;
        }
        serde_json::from_value(sent).unwrap()
    };
    let text = |kind| crate::control::holder_text(&owner(kind));
    assert_eq!(text(serde_json::json!("rpc")), "bench (rpc)");
    assert_eq!(text(serde_json::json!("gdb")), "bench (gdb)");
    assert_eq!(text(serde_json::json!("robot")), "bench (robot)");
    // Older hub sends no kind
    assert_eq!(text(serde_json::Value::Null), "bench");
}

#[test]
fn the_running_line_names_the_command_and_who_sent_it() {
    let line = |sent: serde_json::Value| {
        crate::control::running_text(&serde_json::from_value(sent).unwrap())
    };
    let origin = serde_json::json!({"connection_id": 3, "client_id": "bench", "kind": "rpc"});
    assert_eq!(
        line(serde_json::json!({"operation_id": 7, "kind": "flash.program", "origin": origin})),
        "flash.program (operation 7) from bench (rpc) is still running; \
         its result comes as a session.operation event"
    );
    // A method this build never saw prints as sent
    assert_eq!(
        line(serde_json::json!({"operation_id": 7, "kind": "a.later_method", "origin": origin})),
        "a.later_method (operation 7) from bench (rpc) is still running; \
         its result comes as a session.operation event"
    );
    assert_eq!(
        line(serde_json::json!({"operation_id": 7, "kind": "flash.program"})),
        "flash.program (operation 7) is still running; \
         its result comes as a session.operation event"
    );
    let unnamed = serde_json::json!({"connection_id": 3, "client_id": null, "kind": "rpc"});
    assert_eq!(
        line(serde_json::json!({"operation_id": 7, "kind": "flash.program", "origin": unnamed})),
        "flash.program (operation 7) from unnamed connection 3 (rpc) is still running; \
         its result comes as a session.operation event"
    );
    // Older hub sends no kind
    let kindless = serde_json::json!({"connection_id": 3, "client_id": "bench"});
    assert_eq!(
        line(serde_json::json!({"operation_id": 7, "kind": "flash.program", "origin": kindless})),
        "flash.program (operation 7) from bench is still running; \
         its result comes as a session.operation event"
    );
}

/// Target voltage in mV or not measured, exit 0
#[test]
fn vtref_prints_millivolts_or_not_measured() {
    assert_eq!(
        crate::probe::vtref_text(Some(3304), None),
        "target voltage: 3304 mV\n"
    );
    assert_eq!(
        crate::probe::vtref_text(None, None),
        "target voltage: not measured\n"
    );
}

/// Notes only on no, missing watchpoint count not shown as 0
#[test]
fn session_capabilities_notes_only_the_fields_the_hub_cannot_make_true_today() {
    let capabilities: opi_protocol::Capabilities = serde_json::from_value(serde_json::json!({
        "debug": true, "flash": false, "hardware_breakpoints": false, "software_breakpoints": true,
        "watchpoints": false, "trace": true, "swd": false, "jtag": true, "attach_under_reset": false,
        "hardware_breakpoint_count": 0, "max_memory_block_bytes": 1024
    }))
    .unwrap();
    let id = format!("sess-{:032x}", 7).parse().unwrap();
    assert_eq!(
        crate::session::capabilities_text(id, &capabilities),
        format!(
            "session {id}\n  debug: yes\n  flash: no\n  hardware breakpoints: no\n  \
             hardware breakpoint count: 0\n  software breakpoints: yes\n  watchpoints: no\n  \
             watchpoint count: not reported\n  trace: yes\n  transport in use: JTAG\n  \
             attach under reset: no\n  largest memory block: 1024 bytes\n"
        )
    );
}

/// A breakpoint count the hub could not read is not shown as 0
#[test]
fn session_capabilities_says_when_the_breakpoint_count_was_not_reported() {
    let capabilities: opi_protocol::Capabilities = serde_json::from_value(serde_json::json!({
        "debug": true, "flash": true, "hardware_breakpoints": true, "software_breakpoints": false,
        "watchpoints": false, "trace": false, "swd": true, "jtag": false, "attach_under_reset": false,
        "hardware_breakpoint_count": null, "max_memory_block_bytes": 1024
    }))
    .unwrap();
    let id = format!("sess-{:032x}", 7).parse().unwrap();
    let text = crate::session::capabilities_text(id, &capabilities);
    assert!(
        text.contains("  hardware breakpoint count: not reported\n"),
        "{text}"
    );
}

/// The wire in use, never read as what the probe can do
#[test]
fn session_capabilities_names_the_transport_in_use_on_one_line() {
    let id = format!("sess-{:032x}", 7).parse().unwrap();
    for (swd, jtag, line) in [
        (true, false, "SWD"),
        (false, true, "JTAG"),
        (true, true, "SWD and JTAG"),
        (false, false, "neither SWD nor JTAG"),
    ] {
        let capabilities: opi_protocol::Capabilities = serde_json::from_value(serde_json::json!({
            "debug": true, "flash": true, "hardware_breakpoints": true, "software_breakpoints": false,
            "watchpoints": false, "trace": false, "swd": swd, "jtag": jtag, "attach_under_reset": false,
            "hardware_breakpoint_count": 0, "max_memory_block_bytes": 1024
        }))
        .unwrap();
        let text = crate::session::capabilities_text(id, &capabilities);
        let found: Vec<&str> = text
            .lines()
            .filter(|row| row.contains("swd") || row.contains("jtag") || row.contains("transport"))
            .collect();
        assert_eq!(found, [format!("  transport in use: {line}")], "{text}");
    }
}

// Probe short forms, kind or serial prefix matching one probe
fn probe(selector: &str, serial: &str, kind: &str) -> opi_protocol::ProbeIdentity {
    serde_json::from_value(serde_json::json!({
        "selector": selector,
        "serial": serial,
        "firmware_version": null,
        "kind": kind,
        "session_id": null,
        "attaching": false,
        "access": "allowed",
    }))
    .unwrap()
}

fn chosen(probes: &[opi_protocol::ProbeIdentity], wanted: &str) -> Result<String, Failure> {
    crate::session::choose_probe(probes, Some(wanted)).map(|probe| probe.selector.clone())
}

#[test]
fn a_probe_kind_names_the_only_probe_of_that_kind() {
    let probes = [
        probe("jlink-a", "JLINK-0E77", "jlink"),
        probe("dap-a", "00000003", "cmsis_dap"),
    ];
    assert_eq!(chosen(&probes, "JLINK").unwrap(), "jlink-a");
    assert_eq!(chosen(&probes, "cmsis_dap").unwrap(), "dap-a");
}

#[test]
fn a_kind_two_probes_have_is_refused_listing_only_them() {
    let probes = [
        probe("jlink-a", "JLINK-0E77", "jlink"),
        probe("jlink-b", "JLINK-1A20", "jlink"),
        probe("dap-a", "00000003", "cmsis_dap"),
    ];
    let failure = chosen(&probes, "jlink").unwrap_err();
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Usage, "ambiguous_probe")
    );
    assert!(
        failure.message.contains("jlink-a (serial JLINK-0E77)")
            && failure.message.contains("jlink-b (serial JLINK-1A20)")
            && !failure.message.contains("dap-a"),
        "{}",
        failure.message
    );
}

#[test]
fn a_serial_prefix_names_the_only_probe_it_starts() {
    let probes = [
        probe("jlink-a", "JLINK-0E77", "jlink"),
        probe("jlink-b", "JLINK-1A20", "jlink"),
    ];
    assert_eq!(chosen(&probes, "jlink-0e").unwrap(), "jlink-a");
}

#[test]
fn a_serial_prefix_two_probes_start_is_refused_listing_only_them() {
    let probes = [
        probe("dap-a", "00000003", "cmsis_dap"),
        probe("dap-b", "00000004", "cmsis_dap"),
        probe("jlink-a", "JLINK-0E77", "jlink"),
    ];
    let failure = chosen(&probes, "0000000").unwrap_err();
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Usage, "ambiguous_probe")
    );
    assert!(
        failure.message.contains("dap-a")
            && failure.message.contains("dap-b")
            && !failure.message.contains("jlink-a"),
        "{}",
        failure.message
    );
}

#[test]
fn an_exact_serial_wins_over_a_kind_and_a_prefix() {
    // Exact serial beats kind and prefix match
    let exact = probe("dap-a", "JLINK", "cmsis_dap");
    let other = probe("jlink-a", "JLINK-0E77", "jlink");
    assert_eq!(
        chosen(&[exact.clone(), other.clone()], "JLINK").unwrap(),
        "dap-a"
    );
    // Without exact serial kind matches
    assert_eq!(chosen(&[other], "JLINK").unwrap(), "jlink-a");
}

#[test]
fn an_exact_selector_wins_over_another_probes_serial_in_either_order() {
    let by_selector = probe("SER-B", "SER-A", "cmsis_dap");
    let by_serial = probe("sel-b", "SER-B", "cmsis_dap");
    for probes in [
        [by_selector.clone(), by_serial.clone()],
        [by_serial, by_selector],
    ] {
        assert_eq!(chosen(&probes, "SER-B").unwrap(), "SER-B");
    }
}

#[test]
fn a_serial_two_probes_share_is_refused_listing_only_them() {
    // The third serial starts with the shared one
    let probes = [
        probe("sel-a", "SER-A", "cmsis_dap"),
        probe("sel-b", "SER-A", "cmsis_dap"),
        probe("sel-c", "SER-A2", "cmsis_dap"),
    ];
    let failure = chosen(&probes, "SER-A").unwrap_err();
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Usage, "ambiguous_probe")
    );
    assert!(
        failure.message.contains("sel-a (serial SER-A)")
            && failure.message.contains("sel-b (serial SER-A)")
            && !failure.message.contains("sel-c"),
        "{}",
        failure.message
    );
}

#[test]
fn a_probe_flag_nothing_matches_is_unknown_probe() {
    let probes = [
        probe("jlink-a", "JLINK-0E77", "jlink"),
        probe("dap-a", "00000003", "cmsis_dap"),
    ];
    let failure = chosen(&probes, "stlink").unwrap_err();
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Usage, "unknown_probe")
    );
    // Message names every probe form and lists every probe
    assert!(
        failure.message.contains("kind or serial prefix")
            && failure.message.contains("jlink-a")
            && failure.message.contains("dap-a"),
        "{}",
        failure.message
    );
}

/// Check failure prints one stderr line, same in JSON
///
///   return: error message
fn one_error_line(make: impl Fn() -> Failure) -> String {
    let mut lines = Vec::new();
    for json in [false, true] {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        crate::output::print(json, Err(make()), &mut stdout, &mut stderr);
        let line = String::from_utf8(stderr).unwrap();
        assert!(
            line.starts_with("opi: error: ") && line.ends_with('\n') && line.lines().count() == 1,
            "{line:?}"
        );
        let message = line["opi: error: ".len()..line.len() - 1].to_owned();
        assert!(!message.contains(['\n', '\r']), "{line:?}");
        if json {
            let document: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(document["error"]["message"], message.as_str(), "{document}");
        }
        lines.push(message);
    }
    assert_eq!(lines[0], lines[1]);
    lines.remove(0)
}

#[test]
fn each_listing_failure_prints_one_line_with_every_candidate() {
    let probes = [
        "stlink-0 (serial 00000003)".to_owned(),
        "jlink-1 (serial 000123)".to_owned(),
    ];
    assert_eq!(
        one_error_line(|| Failure::probe_needed(&probes)),
        "2 probes are listed; name one with --probe <selector|serial|kind|serial-prefix>: \
         stlink-0 (serial 00000003); jlink-1 (serial 000123)"
    );
    for message in [
        one_error_line(|| Failure::unknown_probe("dap", &probes)),
        one_error_line(|| Failure::ambiguous_probe("0", &probes)),
    ] {
        assert!(
            message.contains(&probes[0]) && message.contains(&probes[1]),
            "{message}"
        );
    }
    let sessions = [
        "session 1: stm32f4 on stlink-0".to_owned(),
        "session 2: nrf52 on jlink-1".to_owned(),
    ];
    let id = "sess-00000000000000000000000000000009".parse().unwrap();
    for message in [
        one_error_line(|| Failure::session_needed(&sessions, 2)),
        one_error_line(|| Failure::unknown_session(id, &sessions)),
    ] {
        assert!(
            message.contains(&sessions[0]) && message.contains(&sessions[1]),
            "{message}"
        );
    }
    assert_eq!(
        one_error_line(|| Failure::confirmation_needed("1 session is open")),
        "1 session is open; no terminal to ask on: pass --yes to go ahead; nothing was done"
    );
    // A question ending in a full stop joins with no doubled stop
    assert_eq!(
        one_error_line(|| Failure::confirmation_needed(
            "This erases the main flash of STM32L432KC; it cannot be undone."
        )),
        "This erases the main flash of STM32L432KC; it cannot be undone; no terminal to ask on: \
         pass --yes to go ahead; nothing was done"
    );
}

#[test]
fn a_hub_message_with_line_breaks_prints_one_line() {
    let failure = |message: &str| {
        let message = message.to_owned();
        move || {
            Failure::client(&ClientError::Hub {
                code: ErrorCode::InvalidState,
                message: message.clone(),
                data: None,
                raw_data: None,
            })
        }
    };
    assert_eq!(one_error_line(failure("first\nsecond")), "first; second");
    // Each run of breaks and spaces becomes one separator
    assert_eq!(
        one_error_line(failure("first  \r\n\n  second \n third\n")),
        "first; second; third"
    );
}

#[test]
fn a_line_ending_in_a_colon_joins_the_next_with_a_space() {
    // Missing argument text, list follows colon
    assert_eq!(
        crate::output::one_line(
            "the following required arguments were not provided:\n  <LENGTH>\n\n"
        ),
        "the following required arguments were not provided: <LENGTH>"
    );
    assert_eq!(
        crate::output::one_line("listed:\n\n  a\n  b:\nc"),
        "listed: a; b: c"
    );
}

#[test]
fn a_line_ending_a_sentence_joins_the_next_with_a_space() {
    for (message, line) in [
        ("Done.\nNext", "Done. Next"),
        ("a?\nb", "a? b"),
        ("a!\n  b\nc", "a! b; c"),
    ] {
        assert_eq!(crate::output::one_line(message), line, "{message:?}");
    }
}

// opi-hub error after uncertain flash, data read as client reads it
fn flash_error(data: serde_json::Value) -> ClientError {
    ClientError::Hub {
        code: ErrorCode::from(-32025),
        message: "worker crashed".to_owned(),
        data: Some(Box::new(serde_json::from_value(data).unwrap())),
        raw_data: None,
    }
}

// Uncertain flash names stage it stopped in and step to run again
// Exit 9, hint after the plain text, none without a next step
#[test]
fn an_uncertain_flash_names_where_it_stopped_and_what_to_run_again() {
    let plain = Failure::client(&flash_error(serde_json::json!({
        "code": "worker_crashed", "target_state_uncertain": true,
    })));
    assert_eq!(plain.exit, Exit::Uncertain);
    assert!(!plain.message.contains("stopped in"), "{}", plain.message);
    assert!(!plain.message.contains("run the"), "{}", plain.message);
    for (data, tail) in [
        (
            serde_json::json!({"code": "worker_crashed", "target_state_uncertain": true,
                               "next_step": "flash.program",
                               "last_progress": {"stage": "program", "bytes_done": 1024,
                                                 "total_bytes": 4096}}),
            "; stopped in program at 1024 of 4096 bytes; the flash may be partly written; \
             run the flash again (it verifies by default)",
        ),
        (
            serde_json::json!({"code": "worker_crashed", "target_state_uncertain": true,
                               "next_step": "flash.program"}),
            "; the flash may be partly written; run the flash again (it verifies by default)",
        ),
        (
            serde_json::json!({"code": "worker_crashed", "target_state_uncertain": true,
                               "next_step": "flash.erase"}),
            "; run the erase again",
        ),
    ] {
        let failure = Failure::client(&flash_error(data.clone()));
        assert_eq!(failure.exit, Exit::Uncertain, "{data}");
        assert_eq!(
            failure.message,
            format!("{}{tail}", plain.message),
            "{data}"
        );
    }
}

// A next step that is not a flash method adds no retry hint
#[test]
fn the_retry_hint_follows_the_next_step_method_only_for_flash() {
    let plain = Failure::client(&flash_error(serde_json::json!({
        "code": "worker_crashed", "target_state_uncertain": true,
    })));
    for next_step in [
        "debug.halt",
        "flash.verify",
        "FLASH.PROGRAM",
        "probe.temperature",
    ] {
        let failure = Failure::client(&flash_error(serde_json::json!({
            "code": "worker_crashed", "target_state_uncertain": true, "next_step": next_step,
        })));
        assert_eq!(failure.message, plain.message, "{next_step}");
    }
    let erase = Failure::client(&flash_error(serde_json::json!({
        "code": "worker_crashed", "target_state_uncertain": true, "next_step": "flash.erase",
    })));
    assert_eq!(erase.message, "worker crashed; run the erase again");
}

// Session status the hub sends, halted on the scripted probe
fn scripted_session() -> serde_json::Value {
    serde_json::json!({
        "session_id": "sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e", "target_epoch": 1,
        "run_state": "halted", "stop_reason": null, "controller": null, "observers": 0,
        "detached_reason": null, "gdb_address": null,
        "gdb_port_fallback": false,
        "target": {"probe_rs_target": "STM32F072RB", "transport": "swd",
                   "provenance": "builtin", "identity_confidence": "explicit"},
        "probe": {"selector": "scripted-probe", "serial": "SCRIPTED", "kind": "cmsis_dap"},
    })
}

// Scripted session status, target warning as given
fn erase_status(warning: Option<&str>) -> opi_protocol::SessionStatus {
    let mut status = scripted_session();
    if let Some(warning) = warning {
        status["target"]["identity_warning"] = warning.into();
    }
    serde_json::from_value(status).unwrap()
}

#[test]
fn an_erase_of_an_unverified_session_says_so_after_the_flash_line_and_marks_its_token() {
    let (lines, token) =
        crate::flash::erase_notice(&erase_status(Some("identity_unverified"))).unwrap();
    assert_eq!(
        lines,
        [
            "erase main flash -> STM32F072RB on probe scripted-probe (serial SCRIPTED)",
            "Target identity is unverified; nothing confirms this is the chip named.",
        ]
    );
    assert!(token.identity_unverified);
    assert_eq!(token.target, "STM32F072RB");
    assert_eq!(token.region, FlashRegion::Main);

    for warning in [None, Some("a_later_warning")] {
        let (lines, token) = crate::flash::erase_notice(&erase_status(warning)).unwrap();
        assert_eq!(lines.len(), 1, "{warning:?}: {lines:?}");
        assert!(!token.identity_unverified, "{warning:?}");
    }
}

#[test]
fn the_attach_text_names_the_targets_identity_warning_by_its_wire_word() {
    const ATTACHED: &str = "attached session sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e: \
                            STM32F072RB on scripted-probe, halted, controller none\n";
    const WIRE: &str = "transport: swd\n";
    const STAYS_OPEN: &str = "it stays open after opi-cli exits; `opi session detach` closes it\n\
                              to make it the default in this terminal, set \
                              OPI_SESSION=sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e\n";

    for word in ["identity_unverified", "a_later_warning"] {
        assert_eq!(
            crate::session::attached_text(&erase_status(Some(word))),
            format!("{ATTACHED}{WIRE}identity warning: {word}\n{STAYS_OPEN}"),
            "{word}"
        );
    }
    assert_eq!(
        crate::session::attached_text(&erase_status(None)),
        format!("{ATTACHED}{WIRE}{STAYS_OPEN}")
    );

    let mut clocked = erase_status(Some("identity_unverified"));
    clocked.speed_khz = Some(4000);
    assert_eq!(
        crate::session::attached_text(&clocked),
        format!(
            "{ATTACHED}probe clock: 4000 kHz\n{WIRE}identity warning: identity_unverified\n{STAYS_OPEN}"
        )
    );
}

// Detection refusal as client reads it
fn detection_failed(data: Option<serde_json::Value>) -> ClientError {
    ClientError::Hub {
        code: ErrorCode::DetectionFailed,
        message: "target identify failed".to_owned(),
        data: data.map(|data| Box::new(serde_json::from_value(data).unwrap())),
        raw_data: None,
    }
}

#[test]
fn an_attach_with_no_target_named_that_fails_to_identify_says_to_name_one() {
    let read = detection_failed(Some(serde_json::json!({"code": "read_failed"})));
    assert_eq!(
        crate::session::attach_hint(None, &read),
        Some(
            "; if the chip's identity could not be read, find its name with `opi target search \
             <part>` and name it (opi session attach --target NAME) to attach without it"
        )
    );
    assert_eq!(
        crate::session::attach_hint(Some("STM32F072RB"), &read),
        None
    );
    assert_eq!(
        crate::session::attach_hint(None, &detection_failed(None)),
        None
    );
    // A refused clock is not an identity problem
    let clock = opi_protocol::WorkerErrorCode::UnsupportedSpeed.as_str();
    assert_eq!(
        crate::session::attach_hint(
            None,
            &detection_failed(Some(serde_json::json!({"code": clock})))
        ),
        None
    );
    // Nor is a fault of the setup, the request or a held probe
    for (action, hinted) in [
        ("fix_setup", false),
        ("fix_request", false),
        ("retry_later", false),
        ("stop", true),
        ("a_later_action", true),
    ] {
        let data = serde_json::json!({"code": "read_failed", "action": action});
        assert_eq!(
            crate::session::attach_hint(None, &detection_failed(Some(data))).is_some(),
            hinted,
            "{action}"
        );
    }
    let other = ClientError::Hub {
        code: ErrorCode::UnknownTarget,
        message: "unknown target".to_owned(),
        data: Some(Box::new(RpcErrorData {
            code: Some("read_failed".to_owned()),
            ..RpcErrorData::default()
        })),
        raw_data: None,
    };
    assert_eq!(crate::session::attach_hint(None, &other), None);
}

#[test]
fn every_transport_value_is_the_contracts_wire_name() {
    use clap::ValueEnum;
    assert_eq!(crate::session::wire_transport(None), None);
    let names: Vec<&str> = commands::TransportArg::value_variants()
        .iter()
        .map(|value| {
            let name = value.to_possible_value().unwrap().get_name().to_owned();
            let wire = crate::session::wire_transport(Some(*value)).unwrap();
            assert_eq!(name, wire.as_str(), "{value:?}");
            wire.as_str()
        })
        .collect();
    assert_eq!(names, ["swd", "jtag", "cjtag", "cjtag_short"]);
}

/// Child that sleeps 30 s unless killed
#[cfg(unix)]
fn sleeping_child() -> std::process::Child {
    std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn a_killed_child_left_as_a_zombie_reads_as_not_running() {
    let mut child = sleeping_child();
    let pid = sysinfo::Pid::from_u32(child.id());
    let mut system = sysinfo::System::new();
    let live_before_kill = life::process_info(&mut system, pid).is_some();
    child.kill().unwrap();
    // Not waited on, so the pid stays a zombie
    let deadline = std::time::Instant::now() + life::HUB_KILL_WAIT;
    let ended = live_before_kill
        && loop {
            if life::process_info(&mut system, pid).is_none() {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
    child.wait().unwrap();
    assert!(live_before_kill, "the child does not read as running");
    assert!(ended, "a zombie still reads as running");
}

/// Kill of a reaped child is not sent: false, not an error
#[cfg(unix)]
#[tokio::test]
async fn a_kill_of_a_process_already_gone_is_not_sent() {
    let mut child = sleeping_child();
    let hub = record(child.id(), 0);
    child.kill().unwrap();
    child.wait().unwrap();
    let paths = opi_protocol::HubPaths {
        run_dir: "hub-data/run".into(),
        log_dir: "hub-data/logs".into(),
    };
    // A fresh System has no entry for the pid, so no kill is sent
    let sent = life::kill(
        &mut sysinfo::System::new(),
        sysinfo::Pid::from_u32(hub.pid),
        &hub,
        &paths,
    )
    .await;
    assert!(matches!(sent, Ok(false)), "{sent:?}");
}

#[test]
fn first_difference_is_the_first_byte_not_read_back() {
    use crate::mem::first_difference;
    let wrote = [0x11, 0x22, 0x33, 0x44];
    assert_eq!(first_difference(&wrote, &wrote), None, "equal");
    assert_eq!(
        first_difference(&wrote, &[0x10, 0x22, 0x33, 0x44]),
        Some((0, Some(0x10))),
        "first byte"
    );
    assert_eq!(
        first_difference(&wrote, &[0x11, 0x22, 0x33, 0x45]),
        Some((3, Some(0x45))),
        "last byte"
    );
    assert_eq!(
        first_difference(&wrote, &[0x11, 0x99, 0x33, 0x00]),
        Some((1, Some(0x99))),
        "the first of two"
    );
    assert_eq!(
        first_difference(&wrote, &[0x11, 0x22]),
        Some((2, None)),
        "short"
    );
    assert_eq!(first_difference(&wrote, &[]), Some((0, None)), "empty read");
    assert_eq!(
        first_difference(&wrote, &[0x11, 0x22, 0x33, 0x44, 0x55]),
        None,
        "a longer read is equal as far as the write goes"
    );
    assert_eq!(
        first_difference(&wrote, &[0x11, 0x99]),
        Some((1, Some(0x99))),
        "a short read that differs names the differing byte"
    );
}

/// Stop wait at the pinned hub: 51.14 s stop bound plus 1 s margin
///
/// A stale pin reads 50.14 s, which the sum test above cannot see
#[test]
fn the_stop_wait_at_the_pinned_hub_is_52_14_seconds() {
    assert_eq!(life::hub_stop_wait(), Duration::from_millis(52_140));
}

fn hub_stopped() -> ClientError {
    use opi_protocol::{HubStopCause, StopAuthority, StopCaller};
    ClientError::HubStopped(HubStopCause {
        forced: false,
        caller: StopCaller::Connection {
            connection_id: 3,
            client_id: Some("cli".to_owned()),
        },
        authority: StopAuthority::Operator,
    })
}

const STOPPED: &str = "opi-hub stopped: forced=false by connection 3 (cli) authority=operator";

#[test]
fn a_hub_stop_exits_3_hub_stopped_on_a_read_and_9_outcome_unknown_on_a_change() {
    let error = hub_stopped();
    assert_eq!(exit_codes::for_client_error(&error), Exit::Hub);

    let read = Failure::client(&error);
    assert_eq!((read.exit, read.name()), (Exit::Hub, "hub_stopped"));
    assert_eq!(read.message, STOPPED);

    let change = Failure::changing(&error);
    assert_eq!(
        (change.exit, change.name()),
        (Exit::Uncertain, "outcome_unknown")
    );
    assert_eq!(
        change.message,
        format!(
            "the connection failed during the call, which may have taken effect: {STOPPED}; \
             `opi session list` shows the sessions now"
        )
    );
    assert_eq!(uncertain_flag(change), true);
    assert_eq!(
        uncertain_flag(Failure::client(&error)),
        serde_json::Value::Null
    );

    let connect = Failure::connect("ws://127.0.0.1:1", &error);
    assert_eq!(
        (connect.exit, connect.name()),
        (Exit::Hub, "hub_unreachable")
    );
    assert_eq!(
        connect.message,
        format!("no opi-hub answers at ws://127.0.0.1:1: {STOPPED}")
    );
}

/// Forced stop notice by signal naming session 42
fn stop_notice() -> opi_protocol::HubStoppingParams {
    use opi_protocol::{HubStopCause, HubStoppingParams, SessionId, StopAuthority, StopCaller};
    HubStoppingParams {
        stop: HubStopCause {
            forced: true,
            caller: StopCaller::Signal,
            authority: StopAuthority::Holder,
        },
        sessions: vec![SessionId::from_be_bytes(42_u128.to_be_bytes())],
    }
}

#[test]
fn the_stop_notice_is_its_own_event_line_and_flash_event_text() {
    let params = stop_notice();
    let (method, value) =
        crate::session::event_line(&opi_client::Event::HubStopping(params.clone()));
    assert_eq!(method, "hub.stopping");
    assert_eq!(value, serde_json::to_value(&params).unwrap());
    assert_eq!(
        crate::session::event_text(&method, &value),
        "hub.stopping -: forced=true by signal authority=holder; closes 1 session(s)\n"
    );
}

// Flash gate refusal as client reads it, data as given
fn gate_refusal(code: ErrorCode, data: serde_json::Value) -> ClientError {
    ClientError::Hub {
        code,
        message: "flash gate rejected".to_owned(),
        data: Some(Box::new(serde_json::from_value(data).unwrap())),
        raw_data: None,
    }
}

#[test]
fn a_regions_overlap_refusal_is_accepted_as_given_and_without_a_terminal_names_it() {
    use opi_protocol::UserFileCheck;

    const DETAIL: &str = "target STM32F072RB in user.yaml: flash regions overlap";
    let refusal = gate_refusal(
        ErrorCode::FlashGateRejected,
        serde_json::json!({"code": "user_file_check_failed", "checks": ["regions_overlap"],
                           "detail": DETAIL, "action": "confirm",
                           "target_state_uncertain": false}),
    );
    let (checks, detail) = crate::flash::user_file_refusal(&refusal).unwrap();
    assert_eq!(checks, [UserFileCheck::RegionsOverlap]);
    assert_eq!(detail.as_deref(), Some(DETAIL));
    let what = crate::flash::user_file_what("STM32F072RB", &checks, detail.as_deref());
    assert_eq!(
        what,
        format!("the target STM32F072RB failed regions_overlap: {DETAIL}")
    );
    assert_eq!(
        crate::flash::user_file_what("STM32F072RB", &checks, None),
        "the target STM32F072RB failed regions_overlap"
    );
    let refused = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(
            Confirm {
                yes: false,
                interactive: false,
            }
            .ask(&what, crate::flash::USER_FILE_QUESTION),
        )
        .unwrap_err();
    assert_eq!(refused.exit, Exit::Usage);
    assert_eq!(refused.name(), "confirmation_needed");
    assert!(
        refused.message.contains("failed regions_overlap: "),
        "{}",
        refused.message
    );
}

#[test]
fn the_user_file_question_names_the_debug_engine_not_its_library() {
    let question = crate::flash::USER_FILE_QUESTION;
    assert!(question.contains("debug engine"), "{question}");
    assert!(!question.to_lowercase().contains("probe-rs"), "{question}");
    assert!(question.starts_with("Flash anyway? "), "{question}");
    assert!(question.ends_with("[y/N] "), "{question}");
}

#[test]
fn only_a_confirm_user_file_refusal_with_known_checks_is_asked_about() {
    use opi_protocol::UserFileCheck;

    use serde_json::{Value, json};

    // A refusal that is asked about, each case changes one member
    let full = json!({"code": "user_file_check_failed", "checks": ["regions_overlap"],
                      "detail": "d", "action": "confirm", "target_state_uncertain": false});
    let without = |member: &str| {
        let mut data = full.clone();
        data.as_object_mut().unwrap().remove(member);
        data
    };
    let with = |member: &str, value: Value| {
        let mut data = full.clone();
        data[member] = value;
        data
    };
    let cases = [
        ("checks missing", without("checks")),
        ("checks empty", with("checks", json!([]))),
        (
            "a word this build does not know",
            with("checks", json!(["regions_overlap", "a_later_check"])),
        ),
        ("another cause", with("code", json!("erase_token_mismatch"))),
        ("no cause", without("code")),
        ("action missing", without("action")),
        ("flag missing", without("target_state_uncertain")),
        ("an unknown action", with("action", json!("a_later_action"))),
    ];
    for (case, data) in cases {
        let refusal = gate_refusal(ErrorCode::FlashGateRejected, data);
        assert_eq!(crate::flash::user_file_refusal(&refusal), None, "{case}");
    }
    let asked = [
        (
            "detail missing",
            gate_refusal(ErrorCode::FlashGateRejected, without("detail")),
            None,
        ),
        (
            "another code",
            gate_refusal(ErrorCode::InvalidState, full.clone()),
            Some("d".to_owned()),
        ),
    ];
    for (case, refusal, detail) in asked {
        assert_eq!(
            crate::flash::user_file_refusal(&refusal),
            Some((vec![UserFileCheck::RegionsOverlap], detail)),
            "{case}"
        );
    }
}

#[test]
fn a_lost_progress_event_is_one_note_in_both_modes() {
    use crate::out::Batch;

    let [overflowed, dropped, _] = losses();
    let mut note = Batch::default();
    note.err("opi: note: progress events were lost\n");
    for event in [overflowed, dropped] {
        for json in [true, false] {
            assert_eq!(
                format!("{:?}", crate::flash::event_batch(json, &event)),
                format!("{note:?}"),
                "{event:?} json {json}"
            );
        }
    }
}

/// Hub overflow from 5 to 9, client overflow from 5, hub stopping
fn losses() -> [opi_client::Event; 3] {
    use opi_client::Event;
    use opi_protocol::{HaltCounts, LostEvents, MissedEvents, SessionSubscriptionOverflowedParams};

    let overflowed = Event::Overflowed(SessionSubscriptionOverflowedParams {
        lost: LostEvents {
            first_event_seq: 5,
            last_event_seq: 9,
        },
        sessions: Vec::new(),
        other_sessions: MissedEvents {
            halts: HaltCounts::default(),
            recoveries: 0,
        },
    });
    let dropped = Event::ClientOverflowed {
        first_lost_event_seq: Some(5),
    };
    [overflowed, dropped, Event::HubStopping(stop_notice())]
}

#[test]
fn a_client_overflow_on_the_watch_is_a_loss() {
    use crate::flash::{Own, Step, step};
    use opi_client::Event;
    use opi_protocol::{Method, SessionId};
    use serde_json::{Value, json};

    let session = session_id(42);
    let own = Own {
        connection_id: 1,
        kind: Method::FlashProgram,
        session: SessionId::from_be_bytes(42_u128.to_be_bytes()),
        operation_id: None,
    };
    let stored = Own {
        operation_id: Some(7),
        ..own.clone()
    };
    let operation = |kind: &str, phase: &str, origin: Value| {
        let params = crate::feed::tests::operation(Some(7), kind, phase, origin, json!({}));
        Event::Operation(Box::new(serde_json::from_value(params).unwrap()))
    };
    let from = |connection: u64| json!({"connection_id": connection, "client_id": "cli"});
    let progress = |operation: u64| {
        Event::FlashProgress(
            serde_json::from_value(json!({"event_seq": 3, "session_id": session,
                "operation_id": operation, "stage": "program",
                "bytes_done": 1, "total_bytes": 4}))
            .unwrap(),
        )
    };
    let [overflowed, dropped, stopping] = losses();
    let own_end = operation("flash.program", "result", from(1));
    let Event::Operation(end) = &own_end else {
        unreachable!()
    };
    let rows = [
        ("client overflow", &own, dropped, Step::Lost),
        ("overflow", &own, overflowed, Step::Lost),
        ("hub stopping", &own, stopping, Step::Lost),
        ("own end", &own, own_end.clone(), Step::End(end.clone())),
        (
            "other connection",
            &own,
            operation("flash.program", "cancelled", from(2)),
            Step::Skip,
        ),
        (
            "no origin",
            &own,
            operation("flash.program", "cancelled", Value::Null),
            Step::Skip,
        ),
        (
            "own issued",
            &own,
            operation("flash.program", "issued", from(1)),
            Step::Issued(7),
        ),
        (
            "issued of another connection",
            &own,
            operation("flash.program", "issued", from(2)),
            Step::Skip,
        ),
        (
            "erase against a program",
            &own,
            operation("flash.erase", "cancelled", from(1)),
            Step::Skip,
        ),
        ("progress, no id stored", &own, progress(7), Step::Progress),
        (
            "progress of the stored id",
            &stored,
            progress(7),
            Step::Progress,
        ),
        (
            "progress of another operation",
            &stored,
            progress(8),
            Step::Skip,
        ),
    ];
    for (case, own, event, expected) in rows {
        assert_eq!(step(&event, own), expected, "{case}");
    }
}

/// Fixture session id with number n
fn session_id(n: u32) -> String {
    format!("sess-{n:032x}")
}

// Human tables pinned as printed, column width is the widest cell
fn session_status(n: u32, run_state: &str, attached: bool) -> serde_json::Value {
    let mut status = scripted_session();
    status["session_id"] = session_id(n).into();
    status["run_state"] = run_state.into();
    if !attached {
        status["probe"] = serde_json::Value::Null;
        status["target"] = serde_json::Value::Null;
    }
    status
}

#[test]
fn the_session_table_pads_each_column_to_its_widest_cell() {
    let sessions: Vec<opi_protocol::SessionStatus> = serde_json::from_value(serde_json::json!([
        session_status(1, "halted", true),
        session_status(2, "running", false),
    ]))
    .unwrap();
    assert_eq!(
        crate::session::table(&sessions),
        "SESSION                                STATE    TARGET       PROBE           CONTROLLER\n\
         sess-00000000000000000000000000000001  halted   STM32F072RB  scripted-probe  none\n\
         sess-00000000000000000000000000000002  running  -            -               none\n"
    );
}

#[test]
fn a_target_pick_skips_detached_sessions_and_a_session_pick_counts_them() {
    use crate::session::{Pickable, choose_session};
    let statuses = |list: Vec<serde_json::Value>| -> Vec<opi_protocol::SessionStatus> {
        serde_json::from_value(list.into()).unwrap()
    };
    let live = |n| session_status(n, "halted", true);
    let detached = session_status(2, "detached", false);
    let id = |n: u32| -> opi_protocol::SessionId { session_id(n).parse().unwrap() };
    let refused = |sessions: &[opi_protocol::SessionStatus], pickable| {
        let failure = choose_session(sessions, pickable).unwrap_err();
        assert_eq!(failure.name(), "session_needed");
        failure.message
    };

    let live_and_detached = statuses(vec![live(1), detached.clone()]);
    assert_eq!(
        choose_session(&live_and_detached, Pickable::Live).unwrap(),
        id(1)
    );
    let message = refused(&live_and_detached, Pickable::Listed);
    assert!(message.starts_with("2 sessions are open"), "{message}");

    let only_detached = statuses(vec![detached.clone()]);
    let message = refused(&only_detached, Pickable::Live);
    assert!(
        message.starts_with("no usable session: 1 detached; `opi session attach` opens one:"),
        "{message}"
    );
    assert!(!message.contains("--session <id>"), "{message}");
    assert!(message.contains(&id(2).to_string()), "{message}");
    assert_eq!(
        choose_session(&only_detached, Pickable::Listed).unwrap(),
        id(2)
    );

    let message = refused(&statuses(vec![live(1), live(3)]), Pickable::Live);
    assert!(message.starts_with("2 sessions are open"), "{message}");
    // Several usable: every listed session, the detached one too
    let message = refused(&statuses(vec![live(1), detached, live(3)]), Pickable::Live);
    assert!(message.starts_with("3 sessions are open"), "{message}");
    assert!(message.contains(&id(2).to_string()), "{message}");

    let message = refused(&[], Pickable::Live);
    assert!(message.starts_with("no session is open"), "{message}");
}

#[test]
fn the_target_table_pads_each_column_to_its_widest_cell() {
    let targets: Vec<opi_protocol::TargetCatalogEntry> =
        serde_json::from_value(serde_json::json!([
            {"family": "STM32F0 Series", "provenance": "builtin", "target": "STM32F072RB"},
            {"family": "nRF52", "provenance": "user", "target": "nRF52840_xxAA"},
        ]))
        .unwrap();
    assert_eq!(
        crate::target::table(&targets),
        "TARGET         FAMILY          PROVENANCE\n\
         STM32F072RB    STM32F0 Series  builtin\n\
         nRF52840_xxAA  nRF52           user\n"
    );
}

#[test]
fn the_probe_table_shows_who_holds_a_probe_and_notes_only_a_denied_one() {
    let probe = |selector: &str,
                 serial: Option<&str>,
                 session: Option<&str>,
                 attaching: bool,
                 access: &str| {
        serde_json::json!({"selector": selector, "serial": serial, "firmware_version": null,
            "kind": "cmsis_dap", "session_id": session, "attaching": attaching, "access": access})
    };
    let session = "sess-00000000000000000000000000000007";
    let json = serde_json::json!({"probes": [
        probe("scripted-probe", Some("SCRIPTED"), Some(session), false, "allowed"),
        probe("dap-a", None, None, true, "allowed"),
        probe("dap-b", None, None, false, "denied"),
        probe("dap-c", None, None, false, "not_checked"),
    ]});
    let list: opi_protocol::ProbeListResult = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(
        crate::probe::human(&list, &json),
        "SELECTOR        KIND       SERIAL    SESSION\n\
         scripted-probe  cmsis_dap  SCRIPTED  sess-00000000000000000000000000000007\n\
         dap-a           cmsis_dap  -         attaching\n\
         dap-b           cmsis_dap  -         -\n\
         dap-c           cmsis_dap  -         -\n\
         dap-b: no access: see opi doctor\n"
    );
}

#[test]
fn the_register_table_pads_each_column_to_its_widest_cell() {
    let register = |name: &str, value: u64, available: bool| opi_protocol::RegisterValue {
        name: name.to_owned(),
        value,
        available,
    };
    let registers = [
        register("r0", 0x2000_0400, true),
        register("primask", 0, false),
    ];
    assert_eq!(
        crate::reg::table(&registers),
        "NAME     VALUE
\
         r0       0x20000400
\
         primask  unavailable
"
    );
}

/// Byte-length width, non-ASCII cell pads its column wider than text
#[test]
fn a_table_pads_to_the_widest_cell_in_bytes_and_trims_each_line_end() {
    let rows = vec![
        ["a".to_owned(), "µs".to_owned(), "x".to_owned()],
        ["long".to_owned(), "ab".to_owned(), String::new()],
    ];
    assert_eq!(
        crate::output::text_table(["H1", "H2", "H3"], rows),
        "H1    H2   H3\na     µs   x\nlong  ab\n"
    );
}

// Remembered probe file in a temp folder
fn picking_in(dir: &Path) -> Picking {
    Picking {
        file: Ok(dir.join("opi-cli.json")),
        terminal: false,
    }
}

fn file_json(dir: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(dir.join("opi-cli.json")).unwrap()).unwrap()
}

#[test]
fn a_missing_remembered_file_is_no_choice() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(picking_in(dir.path()).remembered().unwrap(), None);
}

#[test]
fn a_malformed_remembered_file_is_a_warning_naming_it_and_the_next_choice_replaces_it() {
    let dir = tempfile::tempdir().unwrap();
    let picking = picking_in(dir.path());
    for content in ["{\"probe\":", "[\"SER-A\"]"] {
        std::fs::write(dir.path().join("opi-cli.json"), content).unwrap();
        let error = picking.remembered().unwrap_err();
        assert!(
            matches!(&error, FileError::Read(_, cause) if cause.kind() == std::io::ErrorKind::InvalidData),
            "{error:?}"
        );
        let warning = error.to_string();
        assert!(
            warning.starts_with("cannot read the remembered probe from ")
                && warning.contains("opi-cli.json")
                && warning.ends_with("; going on without it"),
            "{warning}"
        );
    }
    picking.remember(&probe("a", "SER-A", "cmsis_dap")).unwrap();
    assert_eq!(picking.remembered().unwrap(), Some("SER-A".to_owned()));
}

#[test]
fn remembering_keeps_other_members_and_leaves_no_temp_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("opi-cli.json"),
        r#"{"other": 1, "probe": {"note": "kept", "serial": "SER-A"}}"#,
    )
    .unwrap();
    let picking = picking_in(dir.path());
    assert_eq!(picking.remembered().unwrap(), Some("SER-A".to_owned()));
    picking.remember(&probe("b", "SER-B", "cmsis_dap")).unwrap();
    assert_eq!(
        file_json(dir.path()),
        serde_json::json!({"other": 1, "probe": {"note": "kept", "serial": "SER-B"}})
    );
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["opi-cli.json"]);
}

// Same serial writes nothing, new serial leaves file 0600 (POSIX)
#[test]
fn remembering_a_new_serial_leaves_the_file_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("opi-cli.json");
    std::fs::write(&file, r#"{"probe": {"serial": "SER-A"}}"#).unwrap();
    #[cfg(unix)]
    {
        opi_crash::test_support::set_mode(&file, 0o644).unwrap();
    }
    let picking = picking_in(dir.path());
    picking.remember(&probe("a", "SER-A", "cmsis_dap")).unwrap();
    #[cfg(unix)]
    {
        let mode = opi_crash::test_support::mode(&file).unwrap();
        assert_eq!(mode, 0o644, "{mode:o}");
    }
    picking.remember(&probe("b", "SER-B", "cmsis_dap")).unwrap();
    assert_eq!(picking.remembered().unwrap(), Some("SER-B".to_owned()));
    #[cfg(unix)]
    {
        let mode = opi_crash::test_support::mode(&file).unwrap();
        assert_eq!(mode, 0o600, "{mode:o}");
    }
}

#[test]
fn remembering_makes_the_missing_state_folder() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state").join("opi-hub");
    picking_in(&state)
        .remember(&probe("a", "SER-A", "cmsis_dap"))
        .unwrap();
    assert_eq!(
        file_json(&state),
        serde_json::json!({"probe": {"serial": "SER-A"}})
    );
}

#[test]
fn a_probe_without_a_serial_is_not_remembered_and_the_old_choice_stays() {
    let dir = tempfile::tempdir().unwrap();
    let picking = picking_in(dir.path());
    let mut no_serial = probe("a", "SER-A", "cmsis_dap");
    no_serial.serial = None;
    picking.remember(&no_serial).unwrap();
    assert!(!dir.path().join("opi-cli.json").exists());
    picking.remember(&probe("b", "SER-B", "cmsis_dap")).unwrap();
    picking.remember(&no_serial).unwrap();
    assert_eq!(picking.remembered().unwrap(), Some("SER-B".to_owned()));
}

#[test]
fn a_failed_write_or_no_state_folder_is_a_warning_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("a-file");
    std::fs::write(&blocker, "").unwrap();
    let picking = picking_in(&blocker);
    let error = picking
        .remember(&probe("a", "SER-A", "cmsis_dap"))
        .unwrap_err();
    assert!(matches!(error, FileError::Write(..)), "{error:?}");
    let warning = error.to_string();
    assert!(
        warning.starts_with("cannot remember the probe in ") && warning.contains("a-file"),
        "{warning}"
    );
    let nowhere = Picking {
        file: Err(Failure::no_user_directory("HOME is not set")),
        terminal: false,
    };
    let expected = "no remembered probe file: no per-user opi-hub directory: HOME is not set";
    assert_eq!(nowhere.remembered().unwrap_err().to_string(), expected);
    let error = nowhere
        .remember(&probe("a", "SER-A", "cmsis_dap"))
        .unwrap_err();
    assert_eq!(error.to_string(), expected);
}

#[test]
fn the_number_question_needs_a_terminal_and_no_json_flag() {
    let environment = |interactive| Environment {
        interactive,
        ..Environment::default()
    };
    for (interactive, json, terminal) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let picking = Picking::new(&environment(interactive), json);
        assert_eq!(picking.terminal, terminal, "{interactive} {json}");
    }
}

fn pair() -> [opi_protocol::ProbeIdentity; 2] {
    [
        probe("sel-a", "SER-A", "jlink"),
        probe("sel-b", "SER-B", "cmsis_dap"),
    ]
}

fn usage_name(result: Result<Choice<'_>, Failure>) -> String {
    let failure = result.unwrap_err();
    assert_eq!(failure.exit, Exit::Usage, "{}", failure.message);
    failure.name().to_owned()
}

#[test]
fn a_remembered_probe_among_several_is_used_at_a_terminal() {
    let probes = pair();
    assert_eq!(
        choose(&probes, None, Some("SER-B"), true).unwrap(),
        Choice::Remembered(&probes[1])
    );
}

#[test]
fn without_a_terminal_the_remembered_probe_is_only_named() {
    let probes = pair();
    assert_eq!(
        choose(&probes, None, Some("SER-B"), false).unwrap(),
        Choice::Several(Some(&probes[1]))
    );
}

#[test]
fn a_remembered_probe_not_listed_leaves_the_old_rule() {
    let probes = pair();
    assert_eq!(
        choose(&probes, None, Some("SER-C"), true).unwrap(),
        Choice::Several(None)
    );
    assert_eq!(
        choose(&probes[..1], None, Some("SER-C"), true).unwrap(),
        Choice::Only(&probes[0])
    );
    let failure = choose(&[], None, Some("SER-C"), true).unwrap_err();
    assert_eq!(failure.name(), "no_probe");
}

#[test]
fn the_probe_flag_wins_over_the_remembered_probe() {
    let probes = pair();
    assert_eq!(
        choose(&probes, Some("sel-a"), Some("SER-B"), true).unwrap(),
        Choice::Named(&probes[0])
    );
    assert_eq!(
        usage_name(choose(&probes, Some("nope"), Some("SER-B"), true)),
        "unknown_probe"
    );
}

#[test]
fn the_remembered_probe_is_matched_by_serial_never_by_selector() {
    // Same probe under a new selector
    let renamed = [
        probe("sel-a", "SER-A", "cmsis_dap"),
        probe("new-b", "SER-B", "cmsis_dap"),
    ];
    assert_eq!(
        choose(&renamed, None, Some("SER-B"), true).unwrap(),
        Choice::Remembered(&renamed[1])
    );
    // Remembered value equal to a selector only
    let probes = pair();
    assert_eq!(
        choose(&probes, None, Some("sel-b"), true).unwrap(),
        Choice::Several(None)
    );
    // Two probes with the remembered serial
    let twins = [
        probe("sel-a", "SER-A", "cmsis_dap"),
        probe("sel-b", "SER-A", "cmsis_dap"),
    ];
    assert_eq!(
        choose(&twins, None, Some("SER-A"), true).unwrap(),
        Choice::Several(None)
    );
}

#[test]
fn the_remembered_word_uses_the_remembered_probe_in_any_mode() {
    let probes = pair();
    for terminal in [false, true] {
        assert_eq!(
            choose(&probes, Some("remembered"), Some("SER-B"), terminal).unwrap(),
            Choice::Remembered(&probes[1])
        );
    }
    assert_eq!(
        choose(&probes[1..], Some("remembered"), Some("SER-B"), false).unwrap(),
        Choice::Remembered(&probes[1])
    );
}

#[test]
fn the_remembered_word_with_nothing_remembered_or_not_listed_is_unknown_probe() {
    let probes = pair();
    for remembered in [None, Some("SER-C"), Some("sel-a")] {
        let failure = choose(&probes, Some("remembered"), remembered, true).unwrap_err();
        assert_eq!(
            (failure.exit, failure.name()),
            (Exit::Usage, "unknown_probe"),
            "{remembered:?}"
        );
        assert!(
            failure.message.contains("sel-a (serial SER-A)"),
            "{}",
            failure.message
        );
    }
}

#[test]
fn a_probe_named_remembered_wins_over_the_word() {
    let by_selector = [
        probe("remembered", "SER-A", "cmsis_dap"),
        probe("sel-b", "SER-B", "cmsis_dap"),
    ];
    let by_serial = [
        probe("sel-a", "remembered", "cmsis_dap"),
        probe("sel-b", "SER-B", "cmsis_dap"),
    ];
    for probes in [&by_selector, &by_serial] {
        assert_eq!(
            choose(probes, Some("remembered"), Some("SER-B"), false).unwrap(),
            Choice::Named(&probes[0])
        );
    }
}

#[test]
fn two_probes_named_remembered_are_refused_not_the_word() {
    let probes = [
        probe("sel-a", "remembered", "cmsis_dap"),
        probe("sel-b", "remembered", "cmsis_dap"),
        probe("sel-c", "SER-C", "cmsis_dap"),
    ];
    let failure = choose(&probes, Some("remembered"), Some("SER-C"), false).unwrap_err();
    assert_eq!(
        (failure.exit, failure.name()),
        (Exit::Usage, "ambiguous_probe")
    );
    assert!(
        failure.message.contains("sel-a")
            && failure.message.contains("sel-b")
            && !failure.message.contains("sel-c"),
        "{}",
        failure.message
    );
}

#[test]
fn a_listed_number_picks_that_probe_and_the_list_is_numbered_from_one() {
    let probes = pair();
    let dir = tempfile::tempdir().unwrap();
    let mut output = Vec::new();
    let answer = ask_line(
        &mut std::io::Cursor::new(" 2\n"),
        &mut output,
        &number_question(&probes),
    );
    let probe = pick_number(&picking_in(dir.path()), &probes, answer).unwrap();
    assert_eq!(probe, &probes[1]);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "2 probes are listed:\n  1. sel-a (serial SER-A)\n  2. sel-b (serial SER-B)\nPick a probe (1-2): "
    );
    // Picked probe remembered
    assert_eq!(file_json(dir.path())["probe"]["serial"], "SER-B");
}

#[test]
fn any_other_answer_to_the_number_question_is_probe_needed() {
    let probes = pair();
    let dir = tempfile::tempdir().unwrap();
    for answer in ["0\n", "3\n", "two\n", "\n", ""] {
        let failure =
            pick_number(&picking_in(dir.path()), &probes, Ok(answer.to_owned())).unwrap_err();
        assert_eq!(
            (failure.exit, failure.name()),
            (Exit::Usage, "probe_needed"),
            "{answer:?}"
        );
        assert!(
            failure.message.contains("sel-b (serial SER-B)"),
            "{}",
            failure.message
        );
    }
    // Unread answer is probe needed too, nothing remembered
    let failure = pick_number(
        &picking_in(dir.path()),
        &probes,
        Err(std::io::ErrorKind::BrokenPipe.into()),
    )
    .unwrap_err();
    assert_eq!(failure.name(), "probe_needed");
    assert!(!dir.path().join("opi-cli.json").exists());
}

/// Saved session file, pinned byte for byte by tests/feed.rs
const SAVED_LINES: &[u8] = include_bytes!("../tests/fixtures/log-show-saved-lines.jsonl");
/// State line and failed operation line of one session
const FAILED_OPERATION: &[u8] = include_bytes!("../tests/fixtures/session-failed-operation.jsonl");
/// Session id of that fixture
const FAILED_SESSION: &str = "sess-000000000000000000000000000000f1";
/// Arrays deep, past the JSON parser nesting limit of 128
const DEEP_NESTING: usize = 1000;
/// One line of 1 MiB
const LONG_LINE: usize = 1024 * 1024;

#[test]
fn the_fuzz_entry_counts_saved_events_and_an_appended_bad_line() {
    let mut bytes = SAVED_LINES.to_vec();
    bytes.extend_from_slice(b"not a notification\n");
    let read = crate::session_file_for_fuzzing(&bytes);
    assert_eq!(read.json_counts, (8, 1), "{read:?}");
    assert_eq!(read.text_counts, (8, 1), "{read:?}");
}

#[test]
fn the_fuzz_entry_names_the_session_of_a_failed_operation() {
    let read = crate::session_file_for_fuzzing(FAILED_OPERATION);
    assert_eq!(read.errors, 1, "{read:?}");
    let failing = read.failing.map(|session| session.to_string());
    assert_eq!(failing.as_deref(), Some(FAILED_SESSION), "{read:?}");
}

#[test]
fn the_fuzz_entry_returns_on_broken_input() {
    let deep = format!(
        "{{\"method\":\"session.operation\",\"params\":{}}}\n",
        "[".repeat(DEEP_NESTING)
    );
    let long = "x".repeat(LONG_LINE);
    let inputs: [&[u8]; 5] = [
        b"",
        b"\xff\xfe{\"method\":\"session.operation\"}\n",
        b"{\"jsonrpc\":\"2.0\",\"method\":\"session.oper",
        deep.as_bytes(),
        long.as_bytes(),
    ];
    for input in inputs {
        crate::session_file_for_fuzzing(input);
    }
}

#[test]
fn an_unknown_action_word_reads_stop_in_both_modes_and_stays_raw_in_the_data() {
    let failure = || {
        Failure::client(&typed_error(
            ErrorCode::InvalidState,
            "busy",
            Some(Lenient::Unknown("later".to_owned())),
            Some(false),
        ))
    };
    let (stdout, _) = printed(true, failure());
    let document: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(document["error"]["action"], "stop", "{document}");
    assert_eq!(document["error"]["data"]["action"], "later", "{document}");
    let (_, stderr) = printed(false, failure());
    assert_eq!(
        stderr.lines().nth(1),
        Some("opi: reason busy, action stop"),
        "{stderr}"
    );
}

#[test]
fn text_returns_strings_bare_and_other_values_as_json() {
    assert_eq!(crate::output::text(&serde_json::json!("halted")), "halted");
    assert_eq!(crate::output::text(&serde_json::json!(42)), "42");
    assert_eq!(crate::output::text(&serde_json::json!(true)), "true");
    assert_eq!(
        crate::output::text(&serde_json::json!({"a": 1})),
        r#"{"a":1}"#
    );
}

#[test]
fn wire_name_or_dash_from_encoded_text() {
    assert_eq!(
        crate::output::encoded_text(&RunState::LockedUp),
        "locked_up"
    );
    // A map key that is not a string fails to encode
    let unencodable = BTreeMap::from([(vec![1_u8], 1_u8)]);
    assert_eq!(crate::output::encoded_text(&unencodable), "-");
}

/// One RTT read reply as one JSON line
fn rtt_reply_line(next: u64, lost: u64) -> String {
    format!(
        r#"{{"text": "ab\ncd", "next": {next}, "lost": {lost}, "epoch": 1, "stopped": "bytes", "attached": true}}"#
    )
}

/// Lines joined as one input through the RTT fuzz entry
fn rtt_entry(lines: &[String]) -> crate::RttRepliesRead {
    crate::rtt_replies_for_fuzzing(lines.join("\n").as_bytes())
}

/// Settings line of the RTT fuzz entry
fn rtt_settings(json_lines: bool, from: &str) -> String {
    format!(r#"{{"json_lines": {json_lines}, "from": {from}, "channel": 0}}"#)
}

#[test]
fn the_argument_fuzz_entry_parses_a_command() {
    let read = crate::args_for_fuzzing(b"probe\nlist");
    assert_eq!(read.args, 2, "{read:?}");
    assert!(read.parsed, "{read:?}");
    assert!(!read.help_or_version, "{read:?}");
    assert_eq!(read.usage, None, "{read:?}");
    assert_eq!(read.command, "opi probe list", "{read:?}");
}

#[test]
fn the_argument_fuzz_entry_names_a_bad_value() {
    let read = crate::args_for_fuzzing(b"mem\nread\n0x2000\n0");
    assert!(!read.parsed, "{read:?}");
    assert!(!read.help_or_version, "{read:?}");
    assert_eq!(read.command, "opi mem read", "{read:?}");
    let usage = read.usage.as_deref().unwrap_or_default();
    assert!(usage.contains("the length must be 1 to"), "{read:?}");
    assert!(
        usage.ends_with("opi mem read --help shows the usage"),
        "{read:?}"
    );
}

#[test]
fn the_argument_fuzz_entry_takes_help_without_a_usage_line() {
    let read = crate::args_for_fuzzing(b"--help");
    assert!(read.help_or_version, "{read:?}");
    assert!(!read.parsed, "{read:?}");
    assert_eq!(read.usage, None, "{read:?}");
}

#[test]
fn the_argument_fuzz_entry_names_a_missing_command() {
    let read = crate::args_for_fuzzing(b"mem");
    assert!(!read.parsed, "{read:?}");
    assert!(!read.help_or_version, "{read:?}");
    assert_eq!(read.command, "opi mem", "{read:?}");
    assert_eq!(
        read.usage.as_deref(),
        Some("opi mem needs a command; opi mem --help lists them"),
        "{read:?}"
    );
}

#[test]
fn the_argument_fuzz_entry_reads_32_arguments() {
    let mut words = vec!["probe", "list"];
    words.extend(["x"; 30]);
    let read = crate::args_for_fuzzing(words.join("\n").as_bytes());
    words.push("--bogus");
    let longer = crate::args_for_fuzzing(words.join("\n").as_bytes());
    assert_eq!(read.args, 32, "{read:?}");
    assert_eq!(longer.args, 32, "{longer:?}");
    assert_eq!(
        (
            longer.parsed,
            longer.help_or_version,
            &longer.usage,
            &longer.command
        ),
        (
            read.parsed,
            read.help_or_version,
            &read.usage,
            &read.command
        )
    );
}

#[cfg(unix)]
#[test]
fn the_argument_fuzz_entry_takes_a_non_utf8_argument() {
    let read = crate::args_for_fuzzing(b"probe\n\xff");
    assert!(!read.parsed, "{read:?}");
    assert!(read.usage.is_some(), "{read:?}");
}

#[test]
fn the_rtt_fuzz_entry_shows_a_reply() {
    let read = rtt_entry(&[rtt_settings(true, "0"), rtt_reply_line(5, 0)]);
    assert_eq!((read.shown, read.skipped), (1, 0), "{read:?}");
    assert_eq!((read.next, read.lost), (Some(5), Some(0)), "{read:?}");
}

#[test]
fn the_rtt_fuzz_entry_skips_a_line_that_does_not_decode() {
    let no_stopped = r#"{"text": "ab", "next": 2, "lost": 0, "epoch": 1, "attached": true}"#;
    let read = rtt_entry(&[
        rtt_settings(true, "0"),
        "not json".to_owned(),
        no_stopped.to_owned(),
        rtt_reply_line(5, 0),
    ]);
    assert_eq!((read.shown, read.skipped), (1, 2), "{read:?}");
}

#[test]
fn the_rtt_fuzz_entry_runs_nothing_without_settings() {
    let bad_settings = ["not json".to_owned(), rtt_reply_line(5, 0)].join("\n");
    for input in ["", bad_settings.as_str()] {
        let read = crate::rtt_replies_for_fuzzing(input.as_bytes());
        assert_eq!((read.shown, read.skipped), (0, 0), "{input}: {read:?}");
        assert_eq!(read.lost, None, "{input}: {read:?}");
    }
}

#[test]
fn the_rtt_fuzz_entry_takes_a_start_past_the_top() {
    for json_lines in [true, false] {
        let read = rtt_entry(&[
            rtt_settings(json_lines, &u64::MAX.to_string()),
            rtt_reply_line(5, 1),
        ]);
        assert_eq!(read.shown, 1, "json_lines {json_lines}: {read:?}");
        assert_eq!(
            (read.next, read.lost),
            (Some(5), Some(1)),
            "json_lines {json_lines}: {read:?}"
        );
    }
}

#[test]
fn the_rtt_fuzz_entry_holds_a_lost_total_at_the_top() {
    for json_lines in [true, false] {
        let reply = rtt_reply_line(5, u64::MAX);
        let read = rtt_entry(&[rtt_settings(json_lines, "0"), reply.clone(), reply]);
        assert_eq!(read.shown, 2, "json_lines {json_lines}: {read:?}");
        assert_eq!(
            read.lost,
            Some(u64::MAX),
            "json_lines {json_lines}: {read:?}"
        );
    }
}

#[test]
fn the_rtt_fuzz_entry_shows_16_replies() {
    for json_lines in [true, false] {
        let mut lines = vec![rtt_settings(json_lines, "0")];
        lines.extend(std::iter::repeat_n(rtt_reply_line(5, 0), 17));
        let read = rtt_entry(&lines);
        assert_eq!(read.shown, 16, "json_lines {json_lines}: {read:?}");
    }
}

#[test]
fn the_rtt_fuzz_entry_does_not_count_a_skipped_line_toward_the_cap() {
    for json_lines in [true, false] {
        let mut lines = vec![rtt_settings(json_lines, "0"), "not json".to_owned()];
        lines.extend(std::iter::repeat_n(rtt_reply_line(5, 0), 16));
        let read = rtt_entry(&lines);
        assert_eq!(
            (read.shown, read.skipped),
            (16, 1),
            "json_lines {json_lines}: {read:?}"
        );
    }
}

#[test]
fn the_rtt_fuzz_entry_ends_at_the_settings_cursor_without_replies() {
    for json_lines in [true, false] {
        let read = rtt_entry(&[rtt_settings(json_lines, "7")]);
        assert_eq!(
            (read.next, read.lost),
            (Some(7), Some(0)),
            "json_lines {json_lines}: {read:?}"
        );
        let read = rtt_entry(&[rtt_settings(json_lines, r#""latest""#)]);
        assert_eq!(
            (read.next, read.lost),
            (None, Some(0)),
            "json_lines {json_lines}: {read:?}"
        );
    }
}
