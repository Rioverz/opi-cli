//! `opi update` against a local release site with stand-in scripts

mod common;

use std::path::Path;
use std::process::Output;

use common::hub::{code, stderr};
use common::release::{INSTALLS, NEWER, SCRIPT, Site, ends, hash, run};
use common::{document, error_name};
use serde_json::json;

const OWN: &str = env!("CARGO_PKG_VERSION");
const NEWEST: &str = "/latest/download/install.sh";
/// What an install ends, told before it
const ENDS: &str = "A running opi-hub is stopped first, with its open sessions, and every running \
                    opi-mcp of this install is ended. A flash that is writing, or does not answer \
                    in time, stops the update. With OPI_INSTALL_SKIP_HUB_STOP=1 the hub is \
                    not asked or stopped.";

/// Nothing ran and nothing is left in the temporary folder
fn nothing_ran(site: &Site, output: &Output) {
    assert!(!site.marker().exists(), "the script ran: {output:?}");
    no_folder_left(site, output);
}

fn no_folder_left(site: &Site, output: &Output) {
    let left: Vec<_> = std::fs::read_dir(site.temporary())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with("opi-update-"))
        .collect();
    assert!(left.is_empty(), "{left:?} left: {output:?}");
}

/// Requests of an install, in order
fn install_requests() -> Vec<String> {
    let mut paths = vec![NEWEST.to_owned(), format!("/download/v{NEWER}/sha256.sum")];
    if cfg!(windows) {
        paths.push(format!("/download/v{NEWER}/{SCRIPT}"));
    }
    paths
}

#[test]
fn a_release_that_is_not_newer_is_one_request_and_no_install() {
    // Numbers decide, as text 0.9.0 is above 0.10.0
    for version in [OWN, "0.9.0"] {
        let site = Site::new(version, INSTALLS);
        let output = site.opi(&["update", "--yes"]);
        assert_eq!(code(&output), Some(0), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("OPI {version} is the newest release.\n")
        );
        assert_eq!(site.paths(), [NEWEST]);
        nothing_ran(&site, &output);
    }
}

#[test]
fn a_check_tells_of_a_newer_release_and_installs_nothing() {
    let site = Site::new(NEWER, INSTALLS);
    let page = format!("{}/tag/v{NEWER}", site.url);
    let output = site.opi(&["update", "--check"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "OPI update available: {OWN} -> {NEWER}. Release notes and the archive link: {page}. \
             Nothing was installed.\n"
        )
    );
    assert!(!stderr(&output).contains(ENDS), "{output:?}");
    let output = site.opi(&["--json", "update", "--check"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        document(&output)["result"],
        json!({"installed": OWN, "latest": NEWER, "update_available": true, "release_url": page})
    );
    assert_eq!(site.paths(), [NEWEST, NEWEST]);
    nothing_ran(&site, &output);

    let output = site.opi(&["--json", "update", "--check", "--yes"]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(site.paths().len(), 2);
}

#[test]
fn without_a_terminal_and_yes_nothing_is_installed() {
    let site = Site::new(NEWER, INSTALLS);
    let output = site.opi(&["--json", "update"]);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(error_name(&output), "confirmation_needed");
    let error = document(&output)["error"].clone();
    // The message goes on where the sentence has its full stop
    let ends = ENDS.trim_end_matches('.');
    assert!(
        !error["message"].as_str().unwrap().contains(ends),
        "{error}"
    );
    assert_eq!(site.paths(), [NEWEST]);
    nothing_ran(&site, &output);
}

#[cfg(target_os = "linux")]
#[test]
fn the_answer_at_the_terminal_decides_on_the_install() {
    use std::io::Write;

    for (answer, exit) in [("n\n", 2), ("\n", 2), ("y\n", 0)] {
        let site = Site::new(NEWER, INSTALLS);
        let args = ["--json", "update"];
        let mut command = site.command(&args);
        let (leader, follower) = common::terminal_stdin();
        command.stdin(follower);
        std::fs::File::from(leader.try_clone().unwrap())
            .write_all(answer.as_bytes())
            .unwrap();
        let output = run(command, &args);
        drop(leader);
        assert_eq!(code(&output), Some(exit), "{answer:?}: {output:?}");
        let question = format!("{ENDS}\nInstall OPI {NEWER} now? [y/N] ");
        assert!(stderr(&output).contains(&question), "{output:?}");
        if exit == 0 {
            assert!(site.marker().exists(), "{output:?}");
        } else {
            assert_eq!(error_name(&output), "not_confirmed");
            nothing_ran(&site, &output);
        }
    }
}

#[test]
fn an_install_gives_the_script_its_release_and_the_path_of_this_opi() {
    let site = Site::new(NEWER, INSTALLS);
    let output = site.opi(&["--json", "update", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let base = format!("{}/download/v{NEWER}", site.url);
    let given = std::fs::read_to_string(site.marker()).unwrap();
    let given: Vec<&str> = given.lines().collect();
    assert_eq!(given[0], base);
    assert_eq!(
        Path::new(given[1]).canonicalize().unwrap(),
        Path::new(env!("CARGO_BIN_EXE_opi")).canonicalize().unwrap()
    );
    // Sole document on stdout, the script's own output on stderr
    let result = &document(&output)["result"];
    assert_eq!(result["installed"], NEWER, "{result}");
    assert_eq!(result["update_available"], false, "{result}");
    let shown = stderr(&output);
    let (before, _) = shown.split_once("script at work").expect(&shown);
    assert!(before.contains(ENDS), "{shown}");
    assert_eq!(site.paths(), install_requests());
    no_folder_left(&site, &output);
}

/// Every request names opi alone and carries nothing of the user
fn plain_requests(site: &Site, output: &Output) {
    assert_eq!(code(output), Some(0), "{output:?}");
    assert_eq!(site.paths(), install_requests());
    for head in site.requests() {
        let lower = head.to_ascii_lowercase();
        assert!(lower.contains("\r\nuser-agent: opi\r\n"), "{head}");
        for extra in ["x-mine", "cookie", "authorization", "referer", "leak", "?"] {
            assert!(!lower.contains(extra), "{extra}: {head}");
        }
    }
}

#[test]
fn requests_name_opi_and_take_nothing_from_the_curl_settings() {
    let site = Site::new(NEWER, INSTALLS);
    let settings = "header = \"X-Mine: leak\"\nuser-agent = \"leak\"\ncookie = \"leak=1\"\n";
    for name in [".curlrc", "_curlrc"] {
        std::fs::write(site.dir.path().join(name), settings).unwrap();
    }
    plain_requests(&site, &site.opi(&["update", "--yes"]));
}

/// Folder with links to these system programs only
#[cfg(unix)]
fn programs(site: &Site, names: &[&str]) -> std::path::PathBuf {
    let folder = site.dir.path().join("programs");
    std::fs::create_dir(&folder).unwrap();
    for name in names {
        let program = ["/usr/bin", "/bin"]
            .map(|dir| Path::new(dir).join(name))
            .into_iter()
            .find(|path| path.exists())
            .unwrap_or_else(|| panic!("this test needs {name}"));
        std::os::unix::fs::symlink(program, folder.join(name)).unwrap();
    }
    folder
}

#[cfg(unix)]
#[test]
fn without_curl_wget_reads_the_release_and_takes_nothing_from_its_settings() {
    let site = Site::new(NEWER, INSTALLS);
    let settings = "header = X-Mine: leak\nuser_agent = leak\n";
    std::fs::write(site.dir.path().join(".wgetrc"), settings).unwrap();
    let args = ["update", "--yes"];
    let mut command = site.command(&args);
    command.env("PATH", programs(&site, &["wget", "sh"]));
    plain_requests(&site, &run(command, &args));
}

#[test]
fn a_script_that_does_not_match_the_checksum_list_is_not_run() {
    let other = hash(b"another script");
    for sums in [
        format!("{other}  {SCRIPT}\n"),
        format!("{other}  opi-hub.tar.xz\n"),
        String::new(),
    ] {
        let site = Site::new(NEWER, INSTALLS);
        site.put_sums(NEWER, &sums);
        let output = site.opi(&["--json", "update", "--yes"]);
        assert_eq!(code(&output), Some(3), "{sums}: {output:?}");
        assert_eq!(error_name(&output), "release_mismatch", "{sums}");
        nothing_ran(&site, &output);
    }
}

#[test]
fn a_release_that_cannot_be_read_installs_nothing() {
    let unreachable = |site: &Site, output: &Output| {
        assert_eq!(code(output), Some(3), "{output:?}");
        assert_eq!(error_name(output), "release_unreachable");
        nothing_ran(site, output);
    };
    let args = ["--json", "update", "--yes"];
    // Only three plain numbers name a release
    for version in [
        "999.1.2-rc.1",
        "+999.1.2",
        "999.1",
        "999.1.2.3",
        "999.1.2/x",
    ] {
        let site = Site::new(version, INSTALLS);
        unreachable(&site, &site.opi(&args));
        assert_eq!(site.paths(), [NEWEST], "{version}");
    }
    let site = Site::new(NEWER, INSTALLS);
    site.remove(&format!("/download/v{NEWER}/sha256.sum"));
    unreachable(&site, &site.opi(&args));
    site.remove(NEWEST);
    unreachable(&site, &site.opi(&args));
    let mut command = site.command(&args);
    command.env("OPI_UPDATE_URL", "http://127.0.0.1:1");
    unreachable(&site, &run(command, &args));
}

/// The reason in a `release_unreachable` message, without the address before it
fn reason_of(output: &Output) -> String {
    assert_eq!(code(output), Some(3), "{output:?}");
    let error = &document(output)["error"];
    assert_eq!(error["name"], "release_unreachable", "{output:?}");
    let message = error["message"].as_str().unwrap();
    let (_, reason) = message.split_once(" could not be used: ").unwrap();
    reason.to_owned()
}

#[test]
fn a_file_the_site_does_not_have_is_told_with_its_answer() {
    let site = Site::new(NEWER, INSTALLS);
    site.remove(NEWEST);
    let output = site.opi(&["--json", "update", "--yes"]);
    let reason = reason_of(&output);
    assert!(reason.contains("404"), "{reason}");
    nothing_ran(&site, &output);
}

#[cfg(unix)]
#[test]
fn a_curl_that_cannot_start_is_told_and_wget_does_not_stand_in() {
    let site = Site::new(NEWER, INSTALLS);
    let args = ["--json", "update", "--yes"];
    let folder = programs(&site, &["wget", "sh"]);
    // Not executable
    std::fs::write(folder.join("curl"), "").unwrap();
    let mut command = site.command(&args);
    command.env("PATH", folder);
    let output = run(command, &args);
    let reason = reason_of(&output);
    assert!(
        reason.starts_with("the download program did not start"),
        "{reason}"
    );
    assert_eq!(site.paths(), Vec::<String>::new());
    nothing_ran(&site, &output);
}

#[cfg(unix)]
#[test]
fn without_curl_and_wget_the_error_names_both() {
    let site = Site::new(NEWER, INSTALLS);
    let args = ["--json", "update", "--yes"];
    let mut command = site.command(&args);
    command.env("PATH", programs(&site, &["sh"]));
    let output = run(command, &args);
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = &document(&output)["error"];
    assert_eq!(error["name"], "release_unreachable");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("opi needs curl or wget"), "{message}");
    nothing_ran(&site, &output);
}

#[test]
fn exit_10_with_a_line_is_the_refusal_of_the_script() {
    let refusal = "opi is not in the install folder; nothing was changed";
    for lines in [&[refusal][..], &["first", refusal, " "]] {
        let site = Site::new(NEWER, &ends(lines, 10));
        let output = site.opi(&["--json", "update", "--yes"]);
        assert_eq!(code(&output), Some(5), "{output:?}");
        let error = &document(&output)["error"];
        assert_eq!(error["name"], "update_refused");
        assert_eq!(error["message"], refusal);
        no_folder_left(&site, &output);
    }
}

#[test]
fn any_other_end_of_the_script_is_a_failed_update() {
    let mut scripts = vec![ends(&[], 10), ends(&["a line"], 1), ends(&["a line"], 11)];
    if cfg!(unix) {
        scripts.push("echo 'a line'\nkill -9 $$\n".to_owned());
    }
    for script in scripts {
        let site = Site::new(NEWER, &script);
        let output = site.opi(&["--json", "update", "--yes"]);
        assert_eq!(code(&output), Some(5), "{script}: {output:?}");
        assert_eq!(error_name(&output), "update_failed", "{script}");
        no_folder_left(&site, &output);
    }
}

#[test]
fn a_checksum_list_in_capitals_still_matches_its_script() {
    let site = Site::new(NEWER, INSTALLS);
    // The script as the site serves it, the version line first on unix
    let own = if cfg!(windows) {
        INSTALLS.to_owned()
    } else {
        format!("#!/bin/sh\nOPI_VERSION={NEWER}\n{INSTALLS}")
    };
    let upper = hash(own.as_bytes()).to_ascii_uppercase();
    site.put_sums(NEWER, &format!("{upper} *{SCRIPT}\n"));
    let output = site.opi(&["--json", "update", "--yes"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(site.marker().exists(), "the script did not run: {output:?}");
}

#[cfg(unix)]
#[test]
fn an_empty_update_url_reads_the_public_releases() {
    for root in ["", "/"] {
        let site = Site::new(NEWER, INSTALLS);
        let folder = programs(&site, &[]);
        let asked = folder.join("curl.args");
        // A curl that writes down its arguments and fails, so no network is used
        let curl = folder.join("curl");
        std::fs::write(
            &curl,
            format!("#!/bin/sh\necho \"$@\" > {}\nexit 22\n", asked.display()),
        )
        .unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&curl, mode).unwrap();
        let args = ["--json", "update", "--yes"];
        let mut command = site.command(&args);
        command.env("PATH", &folder).env("OPI_UPDATE_URL", root);
        let output = run(command, &args);
        assert_eq!(code(&output), Some(3), "{root:?}: {output:?}");
        assert_eq!(error_name(&output), "release_unreachable", "{root:?}");
        let asked = std::fs::read_to_string(&asked).unwrap();
        assert!(
            asked
                .ends_with(" https://github.com/Rioverz/opi/releases/latest/download/install.sh\n"),
            "{root:?}: {asked}"
        );
        assert!(site.paths().is_empty(), "{root:?}");
        nothing_ran(&site, &output);
    }
}
