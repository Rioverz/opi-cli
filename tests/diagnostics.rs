//! diagnostics create: saved file is shown report, no opi-hub call

mod common;

use std::fs;
use std::path::Path;

use opi_protocol::DISCOVERY_FILE;
use serde_json::Value;

use common::hub::stderr;

/// Exit code of a usage failure
const USAGE_EXIT: i32 = 2;

/// Session file count of the report saved from a data folder
fn saved_session_text(data: &Path) -> Option<u64> {
    let out = common::temp_dir();
    let file = out.path().join("report.json");
    let output = common::diagnostics_create(data, &file, &["--json", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let report: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    common::report::count(&report, "session_text")
}

#[test]
fn the_saved_report_counts_the_session_file_it_read() {
    let data = common::data_with_session_file();
    assert_eq!(saved_session_text(data.path()), Some(1));
}

#[test]
fn an_empty_data_folder_counts_no_session_file() {
    let data = common::temp_dir();
    assert_eq!(saved_session_text(data.path()), Some(0));
}

#[test]
fn an_existing_output_is_left_as_it_was() {
    let data = common::data_with_session_file();
    let out = common::temp_dir();
    let file = out.path().join("report.json");
    fs::write(&file, "kept").unwrap();
    let output = common::diagnostics_create(data.path(), &file, &["--yes"]);
    assert_eq!(
        output.status.code(),
        Some(USAGE_EXIT),
        "{}",
        stderr(&output)
    );
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        stderr(&output).contains("exists; nothing was written"),
        "{}",
        stderr(&output)
    );
    assert_eq!(fs::read(&file).unwrap(), b"kept");

    let output = common::diagnostics_create(data.path(), &file, &["--json", "--yes"]);
    assert_eq!(output.status.code(), Some(USAGE_EXIT), "{output:?}");
    assert_eq!(common::document(&output)["error"]["name"], "output_exists");
    assert_eq!(fs::read(&file).unwrap(), b"kept");
}

#[cfg(unix)]
#[test]
fn a_dangling_link_counts_as_an_existing_output() {
    let data = common::data_with_session_file();
    let out = common::temp_dir();
    let file = out.path().join("report.json");
    let gone = out.path().join("gone.json");
    std::os::unix::fs::symlink(&gone, &file).unwrap();
    let output = common::diagnostics_create(data.path(), &file, &["--json", "--yes"]);
    assert_eq!(output.status.code(), Some(USAGE_EXIT), "{output:?}");
    assert_eq!(common::document(&output)["error"]["name"], "output_exists");
    assert!(!gone.exists(), "written through the link");
    assert!(file.symlink_metadata().unwrap().file_type().is_symlink());
}

#[test]
fn no_terminal_and_no_yes_saves_nothing() {
    let data = common::data_with_session_file();
    let out = common::temp_dir();
    let file = out.path().join("report.json");
    let output = common::diagnostics_create(data.path(), &file, &[]);
    assert_eq!(
        output.status.code(),
        Some(USAGE_EXIT),
        "{}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("no terminal to ask on"),
        "{}",
        stderr(&output)
    );
    assert!(!file.exists());
}

#[test]
fn yes_saves_the_shown_report_owner_only() {
    let data = common::data_with_session_file();
    let out = common::temp_dir();
    let file = out.path().join("report.json");
    let output = common::diagnostics_create(data.path(), &file, &["--yes"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let saved = fs::read(&file).unwrap();
    assert_eq!(saved, output.stdout);
    let line = format!(
        "opi: report saved to {} ({} bytes)",
        file.display(),
        saved.len()
    );
    assert!(
        stderr(&output).lines().any(|text| text == line),
        "{}",
        stderr(&output)
    );
    let report: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(report["format"], 1);
    #[cfg(unix)]
    {
        let mode = opi_crash::test_support::mode(&file).unwrap();
        assert_eq!(mode, 0o600, "{mode:o}");
    }
}

#[test]
fn json_without_yes_is_a_usage_failure() {
    let data = common::data_with_session_file();
    let out = common::temp_dir();
    let file = out.path().join("report.json");
    let output = common::diagnostics_create(data.path(), &file, &["--json"]);
    assert_eq!(output.status.code(), Some(USAGE_EXIT), "{output:?}");
    assert_eq!(common::document(&output)["error"]["name"], "usage");
    assert!(!file.exists());
}

#[test]
fn json_with_yes_prints_one_document_naming_the_file() {
    let data = common::data_with_session_file();
    let out = common::temp_dir();
    let file = out.path().join("report.json");
    let output = common::diagnostics_create(data.path(), &file, &["--json", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = common::document(&output);
    let saved = fs::read(&file).unwrap();
    let report: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(document["result"]["file"], file.display().to_string());
    assert_eq!(document["result"]["bytes"], saved.len());
    assert_eq!(document["result"]["not_collected"], report["not_collected"]);
}

#[test]
fn a_stale_discovery_file_changes_nothing() {
    let data = common::data_with_session_file();
    let out = common::temp_dir();
    let mut reports = Vec::new();
    for (name, stale) in [("first.json", false), ("second.json", true)] {
        if stale {
            // Run folder is the data folder, the process it names is gone
            fs::write(
                data.path().join(DISCOVERY_FILE),
                r#"{"pid":2147483646,"endpoint":"wss://127.0.0.1:9/","api_version":"1","started_at_ms":1}"#,
            )
            .unwrap();
        }
        let file = out.path().join(name);
        let output = common::diagnostics_create(data.path(), &file, &["--yes"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let mut report: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        report.as_object_mut().unwrap().remove("created_ms");
        reports.push(report);
    }
    assert_eq!(reports[0], reports[1]);
}

#[cfg(unix)]
#[test]
fn the_hub_program_is_only_asked_its_version() {
    let data = common::data_with_session_file();
    let bin = common::temp_dir();
    let out = common::temp_dir();
    let argv = bin.path().join("argv");
    let hub = bin.path().join("opi-hub");
    fs::write(
        &hub,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\necho \"opi-hub 9.9.9\"\n",
            argv.display()
        ),
    )
    .unwrap();
    opi_crash::test_support::set_mode(&hub, 0o755).unwrap();
    let before = common::paths_under(data.path());
    let file = out.path().join("report.json");
    let mut path = std::ffi::OsString::from(bin.path());
    path.push(":");
    path.push(common::system_path());
    let output = common::opi(
        &[
            "diagnostics",
            "create",
            "--output",
            file.to_str().unwrap(),
            "--yes",
        ],
        &[
            ("OPI_HUB_DATA_DIR", data.path().to_str().unwrap()),
            ("PATH", path.to_str().unwrap()),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&argv).unwrap(), "--version\n");
    assert_eq!(
        common::paths_under(data.path()),
        before,
        "files made in the data folder"
    );
    assert!(!data.path().join("run").exists());
    assert!(!data.path().join(DISCOVERY_FILE).exists());
    let report: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        report["versions"]["opi_hub"],
        serde_json::json!(["opi-hub 9.9.9"])
    );
    assert_eq!(common::paths_under(out.path()), [file]);
}
