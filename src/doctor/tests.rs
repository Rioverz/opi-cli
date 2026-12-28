use super::*;
use crate::exit_codes::Exit;

/// The report of a doctor whose hub was not reached, for the failure name
fn report(name: OwnName, url: Option<&str>, more: &[(&str, &str)]) -> String {
    let vars = [
        ("HOME", "/home/user"),
        ("LOCALAPPDATA", "/home/user/local"),
        ("OPI_HUB_DATA_DIR", "/data/hub"),
    ];
    let environment = Environment {
        vars: vars
            .iter()
            .chain(more)
            .map(|(name, value)| ((*name).to_owned(), (*value).into()))
            .collect(),
        ..Environment::default()
    };
    let failure = Failure::own(Exit::Hub, name, "m".to_owned());
    let mut printed = Vec::new();
    let failure = no_hub(failure, &environment, url);
    crate::output::print(false, Err(failure), &mut printed, &mut Vec::new());
    String::from_utf8(printed).unwrap()
}

#[test]
fn only_a_failure_of_the_started_hub_program_points_to_its_output_log() {
    const BELOW: &str = "\nFix: fix the error below, then retry.\n";
    for name in [OwnName::HubExited, OwnName::HubStillStarting] {
        let report = report(name, None, &[]);
        assert!(report.contains("\nFix: open "), "{report}");
        assert!(
            report.contains("; fix any error it reports, then retry.\n"),
            "{report}"
        );
        assert_eq!(report.matches(HUB_OUTPUT_LOG).count(), 2, "{report}");
    }
    for name in [
        OwnName::HubStartFailed,
        OwnName::HubUnreachable,
        OwnName::HubProgramNotFound,
        OwnName::HubAccess,
        OwnName::NoUserDirectory,
        OwnName::HubNotRunning,
        OwnName::ProtocolMismatch,
    ] {
        let report = report(name, None, &[]);
        assert!(report.contains(BELOW), "{report}");
        assert!(!report.contains(HUB_OUTPUT_LOG), "{report}");
    }
    // A key file with no hub named
    let key_file = [("OPI_HUB_KEY_FILE", "/keys/lab.key")];
    let usage = report(OwnName::Usage, None, &key_file);
    assert!(usage.contains(BELOW), "{usage}");

    let url = "wss://127.0.0.1:1";
    let named = report(OwnName::HubUnreachable, Some(url), &[]);
    let check = format!("\nFix: check that the opi-hub at {url} runs and answers, then retry.\n");
    assert!(named.contains(&check), "{named}");
    // This hub answered, so the error below has the fix
    let refused = report(OwnName::HubAccess, Some(url), &[]);
    assert!(refused.contains(BELOW), "{refused}");
    assert!(!refused.contains(HUB_OUTPUT_LOG), "{refused}");
}
