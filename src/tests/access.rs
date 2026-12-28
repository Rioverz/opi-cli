use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::str::FromStr;

use clap::Parser;
use opi_client::{AccessError, ClientError};
use opi_crash::private::{EntryReason, Place, Refusal};
use opi_identity::Fingerprint;
use opi_protocol::{ErrorCode, HostOs, HubPaths};
use serde_json::{Map, json};

use crate::Environment;
use crate::commands::Cli;
use crate::exit_codes::Exit;
use crate::hub::{self, DoctorResult, Finding, HubKey};
use crate::life;
use crate::output::{self, Failure};

/// File mode other accounts can write with
const WRITABLE: u32 = 0o666;

/// Refusal of a file by the check of the opi-hub key
fn refused_entry(path: &Path, reason: EntryReason) -> Refusal {
    Refusal {
        place: Place::Entry,
        kind: None,
        path: path.to_owned(),
        reason,
    }
}

/// One of each opi-hub key refusal
pub(crate) fn access_refusals() -> [AccessError; 11] {
    let path = PathBuf::from("/run/opi/hub.key");
    let url = "wss://127.0.0.1:1".to_owned();
    let key = Fingerprint::from_str(KEY_A).unwrap();
    let other = Fingerprint::from_str(KEY_B).unwrap();
    let io = || Arc::new(std::io::Error::other("denied"));
    [
        AccessError::Unreadable {
            path: path.clone(),
            source: io(),
        },
        AccessError::Unsafe(refused_entry(&path, EntryReason::Rights(WRITABLE))),
        AccessError::Refused {
            url: url.clone(),
            path: path.clone(),
        },
        AccessError::NotTheHub {
            url: url.clone(),
            path: path.clone(),
        },
        AccessError::NamedUnsafe(refused_entry(&path, EntryReason::Link)),
        AccessError::OtherOwner {
            path: path.clone(),
            owner: "other".to_owned(),
        },
        AccessError::NamedRefused {
            url: url.clone(),
            path: path.clone(),
        },
        AccessError::SavedPinMismatch {
            url: url.clone(),
            path: path.clone(),
            presented: other,
            saved: key,
        },
        AccessError::TrustMismatch {
            url,
            given: key,
            presented: other,
        },
        AccessError::PinStore {
            path: path.clone(),
            source: io(),
        },
        AccessError::CertUnusable { path, source: io() },
    ]
}

// Two fingerprints, as 64 digits
const KEY_A: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const KEY_B: &str = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

#[test]
fn a_hub_key_refusal_exits_3_named_hub_access_with_the_clients_text() {
    for refusal in access_refusals() {
        let error = ClientError::Access(refusal);
        for failure in [
            Failure::client(&error),
            Failure::connect("wss://127.0.0.1:1", &error),
        ] {
            assert_eq!(
                (failure.exit, failure.name(), failure.code),
                (Exit::Hub, "hub_access", None),
                "{error:?}"
            );
            assert_eq!(failure.message, error.to_string());
        }
        assert!(!output::connection_lost(&error), "{error:?}");
    }
}

/// Listener that took TCP and never spoke TLS
fn no_secure_connection() -> ClientError {
    ClientError::Access(AccessError::NoSecureConnection {
        url: "wss://127.0.0.1:1".to_owned(),
        source: Arc::new(std::io::Error::other("no TLS")),
    })
}

#[test]
fn a_dial_with_no_secure_connection_exits_3_as_no_hub_answering() {
    let error = no_secure_connection();
    let failure = Failure::connect("wss://127.0.0.1:1", &error);
    assert_eq!(
        (failure.exit, failure.name(), failure.code),
        (Exit::Hub, "hub_unreachable", None)
    );
    assert_eq!(
        failure.message,
        format!("no opi-hub answers at wss://127.0.0.1:1: {error}")
    );
}

/// Account folders of both host rules, plus these variables
pub(super) fn account_vars(extra: &[(&str, &str)]) -> BTreeMap<String, OsString> {
    [
        ("HOME", "/home/user"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("LOCALAPPDATA", "C:/Users/user/AppData/Local"),
    ]
    .iter()
    .chain(extra)
    .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
    .collect()
}

#[test]
fn the_hub_paths_follow_the_host_rule_of_seam_1() {
    let vars = account_vars(&[]);
    let environment = Environment {
        vars: vars.clone(),
        ..Environment::default()
    };
    let absolute = |path: PathBuf| std::path::absolute(&path).unwrap();
    let expected = HubPaths::for_user(None, &vars, HostOs::current()).unwrap();
    let paths = life::hub_paths(&environment).unwrap();
    assert_eq!(paths.run_dir, absolute(expected.run_dir));
    assert_eq!(paths.log_dir, absolute(expected.log_dir));
    let expected = HubPaths::state_dir(None, &vars, HostOs::current()).unwrap();
    assert_eq!(life::state_dir(&environment).unwrap(), absolute(expected));
}

#[test]
fn the_run_folders_add_the_folder_of_a_hub_started_without_the_runtime_variable() {
    let folders = |extra: &[(&str, &str)]| {
        let vars = account_vars(extra);
        life::run_folders(&Environment {
            vars,
            ..Environment::default()
        })
        .unwrap()
    };
    let (primary, fallback) = folders(&[]);
    let mut vars = account_vars(&[]);
    assert_eq!(
        primary,
        life::hub_paths(&Environment {
            vars: vars.clone(),
            ..Environment::default()
        })
        .unwrap()
    );
    vars.remove("XDG_RUNTIME_DIR");
    let without = life::hub_paths(&Environment {
        vars,
        ..Environment::default()
    })
    .unwrap();
    if cfg!(target_os = "linux") {
        assert!(
            primary.run_dir.ends_with("run/user/1000/opi-hub"),
            "{primary:?}"
        );
        assert!(
            without.run_dir.ends_with(".local/state/opi-hub/run"),
            "{without:?}"
        );
        assert_eq!(fallback, Some(without.clone()));
    } else {
        // Windows folders never read the variable
        assert_eq!(fallback, None);
    }
    // Empty counts as unset, a data dir is the one folder
    assert_eq!(folders(&[("XDG_RUNTIME_DIR", "")]), (without, None));
    assert_eq!(folders(&[("OPI_HUB_DATA_DIR", "/data/hub")]).1, None);
}

#[test]
fn only_an_access_error_fails_the_hub_check() {
    let hub = ClientError::Hub {
        code: ErrorCode::InternalError,
        message: "m".to_owned(),
        data: None,
        raw_data: None,
    };
    // Another Hub API fails the check: the hub runs, nothing may connect to it
    for error in super::client_side_errors().into_iter().chain([hub]) {
        let incompatible = matches!(error, ClientError::Incompatible { .. });
        assert_eq!(life::fails_the_hub_check(&error), incompatible, "{error:?}");
    }
    for refusal in access_refusals() {
        let error = ClientError::Access(refusal);
        assert!(life::fails_the_hub_check(&error), "{error:?}");
    }
    assert!(!life::fails_the_hub_check(&no_secure_connection()));
}

#[test]
fn a_bad_fingerprint_text_is_a_usage_error() {
    let bad = Cli::try_parse_from(["opi", "hub", "trust", "--fingerprint", "zz"]).unwrap_err();
    assert_eq!(bad.kind(), clap::error::ErrorKind::ValueValidation, "{bad}");
    assert_eq!(bad.exit_code(), 2);
    let usage = output::usage_error(&bad, "hub trust");
    assert!(usage.contains("64 hexadecimal digits"), "{usage}");
    let both = [
        "opi",
        "hub",
        "trust",
        "--fingerprint",
        KEY_A,
        "--cert",
        "hub.crt",
    ];
    for words in [&both[..], &["opi", "hub", "trust"][..]] {
        let refused = Cli::try_parse_from(words).unwrap_err();
        assert_eq!(refused.exit_code(), 2, "{words:?}: {refused}");
    }
    assert!(Cli::try_parse_from(["opi", "hub", "trust", "--fingerprint", KEY_A]).is_ok());
    assert!(Cli::try_parse_from(["opi", "hub", "trust", "--cert", "hub.crt"]).is_ok());
}

#[test]
fn a_fingerprint_prints_as_64_hex_digits() {
    let paired = "00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:\
                  00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff";
    let paired: String = paired.split_whitespace().collect();
    for text in [KEY_A, paired.as_str()] {
        let fingerprint = Fingerprint::from_str(text).unwrap();
        assert_eq!(hub::fingerprint_text(fingerprint), KEY_A);
    }
}

fn doctor_result(hub_key: Option<HubKey>, action_log: Option<serde_json::Value>) -> DoctorResult {
    let mut other = Map::new();
    if let Some(log) = action_log {
        other.insert("action_log".to_owned(), log);
    }
    DoctorResult {
        findings: vec![Finding {
            kind: "no_device".to_owned(),
            message: "No debug probe is connected.".to_owned(),
            other: Map::new(),
        }],
        hub_key,
        key_problem: None,
        other,
    }
}

#[test]
fn doctor_text_adds_the_key_lines_and_the_action_log_line_when_present() {
    let finding = "no_device: No debug probe is connected.\n";
    let run_folder = HubKey {
        fingerprint: Some(KEY_A.to_owned()),
        key_file: "/run/opi/access.key".to_owned(),
    };
    assert_eq!(
        hub::doctor_text(&doctor_result(Some(run_folder), None)),
        format!("{finding}hub key: {KEY_A}\nhub key file: /run/opi/access.key\n")
    );
    let named = HubKey {
        fingerprint: None,
        key_file: "/keys/lab.key".to_owned(),
    };
    assert_eq!(
        hub::doctor_text(&doctor_result(Some(named), None)),
        format!("{finding}hub key file: /keys/lab.key\n")
    );
    // Only a run folder dial sets a reason
    let unreadable_run_folder = HubKey {
        fingerprint: None,
        key_file: "/run/opi/access.key".to_owned(),
    };
    let mut unread = doctor_result(Some(unreadable_run_folder), None);
    unread.key_problem = Some("no access.key".to_owned());
    assert_eq!(
        hub::doctor_text(&unread),
        format!(
            "{finding}hub key: not readable: no access.key\nhub key file: /run/opi/access.key\n"
        )
    );
    let written =
        json!({"path": "/state/actions.log", "unwritten": 0, "first_unwritten_at_ms": null});
    assert_eq!(
        hub::doctor_text(&doctor_result(None, Some(written))),
        format!("{finding}action log: /state/actions.log\n")
    );
    // 01:02:03.004 UTC on the first day
    let first_ms = 3_723_004;
    let unwritten =
        json!({"path": "/state/actions.log", "unwritten": 3, "first_unwritten_at_ms": first_ms});
    assert_eq!(
        hub::doctor_text(&doctor_result(None, Some(unwritten))),
        format!(
            "{finding}action log: /state/actions.log (3 lines not written since start, first at \
             01:02:03.004 UTC)\n"
        )
    );
}

#[test]
fn doctor_text_has_no_action_log_line_without_the_member() {
    let text = hub::doctor_text(&doctor_result(None, None));
    assert_eq!(text, "no_device: No debug probe is connected.\n");
    // A member that does not read prints nothing, JSON keeps it
    let odd = doctor_result(None, Some(json!({"path": 7})));
    assert!(!hub::doctor_text(&odd).contains("action log"));
    assert_eq!(
        Failure::encode(&odd).unwrap()["action_log"],
        json!({"path": 7})
    );
}
