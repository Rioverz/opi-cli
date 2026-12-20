//! A panic in opi-cli writes one crash record and one stderr line

mod common;

use std::fs;
use std::path::Path;

use opi_crash::test_support::{files_under, lines_with, user_traces};
use opi_crash::{CrashRecord, diagnostics_dir};

/// Hidden first argument that panics right after hook install
const PANIC_AT_START: &str = "--panic-at-start";
/// Exit code of a panic in main
const PANIC_EXIT: i32 = 101;
const WRITTEN: &str = "opi: crash record written: ";
const NOT_WRITTEN: &str = "opi: no crash record written: ";

#[test]
fn a_panic_writes_one_record_in_the_hub_diagnostics_folder() {
    let data = common::temp_dir();
    let diagnostics = diagnostics_dir(&common::hub_log_dir(data.path()));
    fs::create_dir_all(&diagnostics).unwrap();
    // Replaces the data folder common::opi sets
    let output = common::opi(
        &[PANIC_AT_START],
        &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(PANIC_EXIT), "{stderr}");
    assert!(
        stderr.contains("opi panic at start"),
        "Rust's own panic text kept:\n{stderr}"
    );

    let records = files_under(&diagnostics).unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    let record_path = &records[0];
    let name = record_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let pid = name
        .strip_suffix(".json")
        .and_then(|stem| stem.rsplit_once("-opi-"))
        .map(|(_, pid)| pid);
    assert!(pid.is_some_and(|pid| pid.parse::<u32>().is_ok()), "{name}");

    let bytes = fs::read(record_path).unwrap();
    let record: CrashRecord = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(record.program, "opi");
    assert_eq!(record.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(record.message, "opi panic at start");
    let main = Path::new("src").join("main.rs");
    assert_eq!(record.site.map(|site| site.file).as_deref(), main.to_str());
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(user_traces(&text), Vec::<String>::new(), "{text}");

    let written = lines_with(&output.stderr, WRITTEN);
    assert_eq!(written.len(), 1, "{stderr}");
    let expected = format!(
        "{WRITTEN}{}; send it with opi diagnostics create",
        record_path.display()
    );
    assert_eq!(written[0], expected);
    assert!(
        lines_with(&output.stderr, NOT_WRITTEN).is_empty(),
        "{stderr}"
    );
}

#[test]
fn no_log_folder_gives_the_no_folder_line_and_no_record() {
    // Empty counts as unset for each of these
    let output = common::opi(
        &[PANIC_AT_START],
        &[
            ("OPI_HUB_DATA_DIR", ""),
            ("XDG_STATE_HOME", ""),
            ("HOME", ""),
            ("LOCALAPPDATA", ""),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(PANIC_EXIT), "{stderr}");
    assert_eq!(
        lines_with(&output.stderr, NOT_WRITTEN),
        vec![format!("{NOT_WRITTEN}no crash folder given")],
        "{stderr}"
    );
    assert!(lines_with(&output.stderr, WRITTEN).is_empty(), "{stderr}");
}

#[test]
fn a_missing_diagnostics_folder_gives_one_no_record_line_and_no_folder() {
    let data = common::temp_dir();
    let output = common::opi(
        &[PANIC_AT_START],
        &[("OPI_HUB_DATA_DIR", data.path().to_str().unwrap())],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(PANIC_EXIT), "{stderr}");
    assert_eq!(lines_with(&output.stderr, NOT_WRITTEN).len(), 1, "{stderr}");
    assert!(lines_with(&output.stderr, WRITTEN).is_empty(), "{stderr}");
    assert!(!diagnostics_dir(&common::hub_log_dir(data.path())).exists());
    assert!(files_under(data.path()).unwrap().is_empty());
}
