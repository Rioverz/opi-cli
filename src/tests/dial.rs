use std::path::PathBuf;

use opi_protocol::{HostOs, HubPaths};

use super::access::account_vars;
use crate::Environment;
use crate::exit_codes::Exit;
use crate::life::{self, Dial};

const KEY_FILE: &str = "/keys/lab.key";
const DATA_ROOT: &str = "/data/hub";

// Account folders of both host rules, a data root and these variables
fn environment(hub_url: Option<&str>, extra: &[(&str, &str)]) -> Environment {
    let own = [
        ("XDG_STATE_HOME", "/home/user/.local/state"),
        ("OPI_HUB_DATA_DIR", DATA_ROOT),
    ];
    let vars = account_vars(&[&own[..], extra].concat());
    Environment {
        hub_url: hub_url.map(str::to_owned),
        vars,
        ..Environment::default()
    }
}

#[test]
fn a_key_file_without_a_url_is_a_usage_error() {
    let failure =
        life::dial(&environment(None, &[("OPI_HUB_KEY_FILE", KEY_FILE)]), None).unwrap_err();
    assert_eq!((failure.exit, failure.name()), (Exit::Usage, "usage"));
    for name in ["OPI_HUB_KEY_FILE", "--hub", "OPI_HUB_URL"] {
        assert!(failure.message.contains(name), "{}", failure.message);
    }
}

#[test]
fn the_dial_picks_key_file_then_override_then_discovery() {
    let key_file = [("OPI_HUB_KEY_FILE", KEY_FILE)];
    let account = environment(None, &[]);
    let pin_store = HubPaths::default_state_dir(&account.vars, HostOs::current()).unwrap();
    let pin_store = std::path::absolute(&pin_store).unwrap();
    assert_ne!(pin_store, PathBuf::from(DATA_ROOT));

    let by_flag = life::dial(&environment(None, &key_file), Some("wss://flag:1")).unwrap();
    let by_variable = life::dial(&environment(Some("wss://env:1"), &key_file), None).unwrap();
    for (dial, url) in [(by_flag, "wss://flag:1"), (by_variable, "wss://env:1")] {
        let Some(Dial::KeyFile {
            url: dialed,
            key_file,
            pin_store: store,
        }) = dial
        else {
            panic!("not a key file dial: {dial:?}");
        };
        assert_eq!(
            (dialed.as_str(), key_file, store),
            (url, PathBuf::from(KEY_FILE), pin_store.clone())
        );
    }

    let run_dir = life::hub_paths(&account).unwrap().run_dir;
    for blank in ["", "  "] {
        let environment = environment(None, &[("OPI_HUB_KEY_FILE", blank)]);
        let Some(Dial::RunFolder {
            url,
            run_dir: dialed,
        }) = life::dial(&environment, Some("wss://flag:1")).unwrap()
        else {
            panic!("a blank key file is no key file");
        };
        assert_eq!((url.as_str(), dialed), ("wss://flag:1", run_dir.clone()));
        assert!(life::dial(&environment, None).unwrap().is_none());
    }
    assert!(life::dial(&account, None).unwrap().is_none());
}
