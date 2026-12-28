//! opi-cli to TLS opi-hub: dial key, hub check, trust, rotate, doctor

mod common;

use std::path::Path;
use std::time::Instant;

use common::hub::{
    HUB_CERT_FILE, TARGET, catalog, code, hub, hub_server_in, key_cert, key_file_of,
    opi_off_runtime, own_key_copy, pin_text, polling_hub, run_folder_key, scripted_worker, stdout,
    swap_key_cert, tls_listener, unowned_session, url_of, worker_config, wss_url,
};
use common::install::{Hub, Install};
use common::publish::publish;
use common::stall::Stalled;
use common::{document, error_name, hub_paths, paths_under, temp_dir};
use opi_cli::life::{HUB_LOCK_FILE, HUB_START_TIMEOUT};
use opi_crash::private::{FolderKind, PrivateFolder};
use opi_hub::{HubServerTask, RpcState};
use opi_protocol::{ACCESS_KEY_FILE, CONNECT_BOUND, DISCOVERY_FILE};
use serde_json::json;
/// A fingerprint no test hub holds
const NO_HUB_KEY: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Scripted hub over TLS, its access.key written to this run folder
async fn run_folder_hub(run_dir: &Path) -> (HubServerTask, String) {
    let state =
        RpcState::with_supervisor(worker_config(scripted_worker(), &["success"]), catalog());
    let hub = hub_server_in(state, run_dir).spawn().await.unwrap();
    let url = wss_url(hub.local_addr());
    (hub, url)
}

/// Data root with one key, its record naming a listener with another
async fn failing_listener(data: &Path) -> String {
    run_folder_key(data);
    // Its own key registered is unused: no run names this URL by --hub
    let (stand_in, url) = tls_listener().await;
    publish(data, std::process::id(), 1, &url);
    tokio::spawn(async move {
        loop {
            // Each dial fails the check in its handshake
            let _ = stand_in.accept_tls().await;
        }
    });
    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opi_reaches_the_tls_hub_by_its_run_folder() {
    let data = temp_dir();
    let (hub, url) = run_folder_hub(data.path()).await;
    let root = [("OPI_HUB_DATA_DIR", text(data.path()))];
    let by_url = opi_off_runtime(&["--json", "--hub", &url, "hub", "status"], &root).await;
    publish(data.path(), std::process::id(), 1, &url);
    let discovered = opi_off_runtime(&["--json", "hub", "status"], &root).await;
    for output in [by_url, discovered] {
        assert_eq!(code(&output), Some(0), "{output:?}");
        let endpoint = document(&output)["result"]["endpoint"].clone();
        assert!(
            endpoint.as_str().unwrap().starts_with("wss://"),
            "{endpoint}"
        );
    }
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listener_that_fails_the_hub_check_is_not_replaced_by_a_new_hub() {
    let install = Install::new(Hub::Fake("answer"));
    failing_listener(&install.data).await;
    let discovery = install.data.join(DISCOVERY_FILE);
    let record = std::fs::read(&discovery).unwrap();
    // Off the runtime thread, so the listener task keeps accepting
    let output = tokio::task::block_in_place(|| install.opi(&["--json", "probe", "list"]));
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_access");
    // A record a hub left behind is named, with the way out
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "the discovery record {} names this listener: if no opi-hub is running, delete that file",
            discovery.display()
        )),
        "{message}"
    );
    // The fake hub writes its pid file first thing: none was started
    assert!(!install.data.join("fake-hub.pid").exists());
    assert_eq!(std::fs::read(&discovery).unwrap(), record);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_refuses_a_listener_that_fails_the_hub_check() {
    let data = temp_dir();
    let url = failing_listener(data.path()).await;
    let record = std::fs::read(data.path().join(DISCOVERY_FILE)).unwrap();
    let root = [("OPI_HUB_DATA_DIR", text(data.path()))];
    let output = opi_off_runtime(&["--json", "hub", "stop", "--force", "--yes"], &root).await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    assert_eq!(error_name(&output), "hub_access");
    let address = url.strip_prefix("wss://").unwrap();
    assert!(
        std::net::TcpStream::connect(address).is_ok(),
        "the listener was ended"
    );
    assert_eq!(
        std::fs::read(data.path().join(DISCOVERY_FILE)).unwrap(),
        record
    );
    assert!(data.path().join(HUB_LOCK_FILE).exists());
}

/// Account state folder S and data root D of a trust run
struct TrustFolders {
    state: tempfile::TempDir,
    data: tempfile::TempDir,
    keys: tempfile::TempDir,
}

impl TrustFolders {
    fn new() -> Self {
        Self {
            state: temp_dir(),
            data: temp_dir(),
            keys: temp_dir(),
        }
    }

    fn vars<'a>(&'a self, key_file: &'a Path) -> [(&'a str, &'a str); 4] {
        [
            ("OPI_HUB_KEY_FILE", text(key_file)),
            ("XDG_STATE_HOME", text(self.state.path())),
            ("LOCALAPPDATA", text(self.state.path())),
            ("OPI_HUB_DATA_DIR", text(self.data.path())),
        ]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_saves_the_pin_and_a_later_command_uses_it() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let folders = TrustFolders::new();
    let key_file = own_key_copy(&url, folders.keys.path());
    let pin = pin_text(&key_cert(&key_file));
    let vars = folders.vars(&key_file);
    let output = opi_off_runtime(
        &[
            "--json",
            "--hub",
            &url,
            "hub",
            "trust",
            "--fingerprint",
            &pin,
        ],
        &vars,
    )
    .await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let result = document(&output)["result"].clone();
    assert_eq!(
        result,
        json!({"fingerprint": pin, "key_file": text(&key_file)})
    );
    assert!(
        !paths_under(folders.state.path()).is_empty(),
        "no pin store"
    );
    assert!(
        paths_under(folders.data.path()).is_empty(),
        "the pin store went to the data root"
    );
    // The file now names another key: only the saved pin admits this hub
    let other = temp_dir();
    let _other_key = run_folder_key(other.path());
    let other_key_file = hub_paths(other.path()).run_dir.join(ACCESS_KEY_FILE);
    swap_key_cert(&key_file, &key_cert(&other_key_file));
    let status = opi_off_runtime(&["--json", "--hub", &url, "hub", "status"], &vars).await;
    assert_eq!(code(&status), Some(0), "{status:?}");
    // With no pin store the same file fails the hub check
    let unpinned = TrustFolders::new();
    let status = opi_off_runtime(
        &["--json", "--hub", &url, "hub", "status"],
        &unpinned.vars(&key_file),
    )
    .await;
    assert_eq!(code(&status), Some(3), "{status:?}");
    assert_eq!(error_name(&status), "hub_access");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_with_a_wrong_fingerprint_saves_nothing() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let folders = TrustFolders::new();
    let key_file = own_key_copy(&url, folders.keys.path());
    let output = opi_off_runtime(
        &[
            "--json",
            "--hub",
            &url,
            "hub",
            "trust",
            "--fingerprint",
            NO_HUB_KEY,
        ],
        &folders.vars(&key_file),
    )
    .await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    assert_eq!(error_name(&output), "hub_access");
    assert!(
        paths_under(folders.state.path()).is_empty(),
        "a pin was saved"
    );
    hub.shutdown().await;
}

#[test]
fn rotate_is_refused_while_the_hub_runs() {
    let data = temp_dir();
    let state = PrivateFolder::check(data.path(), FolderKind::State).unwrap();
    // What a running hub holds
    let _held = opi_identity::lock_state(&state).unwrap().unwrap();
    let output = common::opi(
        &["--json", "hub", "identity", "rotate"],
        &[("OPI_HUB_DATA_DIR", text(data.path()))],
    );
    assert_eq!(code(&output), Some(5), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_running");
    assert_eq!(
        error["message"],
        "stop opi-hub before rotating its identity"
    );
    assert!(!data.path().join(HUB_CERT_FILE).exists());
}

/// Rotation in this state folder fails with `hub_access`, exit 3
fn assert_rotate_has_no_access(data: &Path) {
    let output = common::opi(
        &["--json", "hub", "identity", "rotate"],
        &[("OPI_HUB_DATA_DIR", text(data))],
    );
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_access", "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.starts_with("cannot rotate the opi-hub key: "),
        "{message}"
    );
}

#[test]
fn rotate_that_cannot_write_a_key_file_exits_3_hub_access() {
    // A folder where the file belongs, so its write fails on every system
    for file in ["hub-identity.key", HUB_CERT_FILE] {
        let data = temp_dir();
        std::fs::create_dir(data.path().join(file)).unwrap();
        assert_rotate_has_no_access(data.path());
    }
}

#[cfg(unix)]
#[test]
fn rotate_in_a_folder_it_cannot_write_exits_3_hub_access() {
    use std::os::unix::fs::PermissionsExt;

    let data = temp_dir();
    let mode = |bits| std::fs::Permissions::from_mode(bits);
    std::fs::set_permissions(data.path(), mode(0o500)).unwrap();
    assert_rotate_has_no_access(data.path());
    std::fs::set_permissions(data.path(), mode(0o700)).unwrap();
}

#[test]
fn rotate_with_the_hub_stopped_prints_the_new_key() {
    let data = temp_dir();
    let output = common::opi(
        &["--json", "hub", "identity", "rotate"],
        &[("OPI_HUB_DATA_DIR", text(data.path()))],
    );
    assert_eq!(code(&output), Some(0), "{output:?}");
    let fingerprint = document(&output)["result"]["fingerprint"].clone();
    let cert = std::fs::read(data.path().join(HUB_CERT_FILE)).unwrap();
    assert_eq!(fingerprint, pin_text(&cert));
    let human = common::opi(
        &["hub", "identity", "rotate"],
        &[("OPI_HUB_DATA_DIR", text(data.path()))],
    );
    let cert = std::fs::read(data.path().join(HUB_CERT_FILE)).unwrap();
    assert_eq!(
        stdout(&human),
        format!(
            "new opi-hub key {}; clients that saved the old key must trust the new one\n",
            pin_text(&cert)
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_prints_the_key_the_dial_proved() {
    // By the run folder: both lines
    let data = temp_dir();
    let (hub, url) = run_folder_hub(data.path()).await;
    let key_file = data.path().join(ACCESS_KEY_FILE);
    let pin = pin_text(&key_cert(&key_file));
    let root = [("OPI_HUB_DATA_DIR", text(data.path()))];
    let output = opi_off_runtime(&["--json", "--hub", &url, "hub", "doctor"], &root).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        document(&output)["result"]["hub_key"],
        json!({"fingerprint": pin, "key_file": text(&key_file)})
    );
    let human = stdout(&opi_off_runtime(&["--hub", &url, "hub", "doctor"], &root).await);
    let lines = format!("hub key: {pin}\nhub key file: {}\n", key_file.display());
    assert!(human.contains(&lines), "{human}");
    hub.shutdown().await;

    // By a named key file: the file only
    let hub = common::hub::hub(&["success"]).await;
    let url = url_of(&hub);
    let key_file = key_file_of(&url).unwrap();
    let output = opi_off_runtime(&["--json", "--hub", &url, "hub", "doctor"], &[]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        document(&output)["result"]["hub_key"],
        json!({"fingerprint": null, "key_file": text(&key_file)})
    );
    let human = stdout(&opi_off_runtime(&["--hub", &url, "hub", "doctor"], &[]).await);
    assert!(!human.contains("hub key: "), "{human}");
    assert!(
        human.contains(&format!("hub key file: {}\n", key_file.display())),
        "{human}"
    );
    hub.shutdown().await;
}

#[test]
fn doctor_prints_the_action_log_of_the_real_hub() {
    let install = Install::new(Hub::Real);
    // Doctor starts the hub, so the dial is by its run folder
    let output = install.opi(&["--json", "hub", "doctor"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let log = document(&output)["result"]["action_log"].clone();
    let path = log["path"].as_str().unwrap();
    // A data root is also the hub's state folder
    assert!(Path::new(path).starts_with(&install.data), "{log}");
    assert_eq!(log["unwritten"], 0, "{log}");
    let human = stdout(&install.opi(&["hub", "doctor"]));
    assert!(human.contains(&format!("action log: {path}\n")), "{human}");
    let output = install.opi(&["--json", "hub", "stop"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rtt_reader_dials_with_the_same_key() {
    let hub = polling_hub(&["rtt"]).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, false).await.to_string();
    // Run folder names another hub: a reader dial of its own fails
    let data = temp_dir();
    failing_listener(data.path()).await;
    let args = [
        "--hub",
        &url,
        "rtt",
        "--session",
        &id,
        "--channel",
        "1",
        "--input",
        "--down-channel",
        "0",
    ];
    let mut run = Stalled::start_in(&args, data, true, true);
    run.write(b"hello\n");
    // Panics with stdout and stderr when no echo comes within the bound
    tokio::task::spawn_blocking(move || {
        run.until("the echo", |out| {
            String::from_utf8_lossy(out).contains("hello\n")
        });
    })
    .await
    .unwrap();
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_override_without_a_local_key_exits_3_hub_access() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = wss_url(listener.local_addr().unwrap());
    // A private run folder with no access.key, as a fresh account has
    let data = temp_dir();
    opi_crash::create_private_dir(data.path()).unwrap();
    let started = Instant::now();
    let output = opi_off_runtime(
        &["--json", "--hub", &url, "hub", "status"],
        &[("OPI_HUB_DATA_DIR", text(data.path()))],
    )
    .await;
    let took = started.elapsed();
    assert_eq!(code(&output), Some(3), "{output:?}");
    let error = document(&output)["error"].clone();
    assert_eq!(error["name"], "hub_access");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("cannot read the opi-hub key at "),
        "{error}"
    );
    assert!(took < CONNECT_BOUND, "took {took:?}");
    // No key, so no dial: the listener saw no connection at all
    assert_eq!(
        listener.accept().map(|_| ()).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn a_started_listener_that_fails_the_hub_check_ends_the_start() {
    // Its drop ends the fake hub the start left running
    let install = Install::new(Hub::Fake("wrong-key"));
    let started = Instant::now();
    let output = install.opi(&["--json", "probe", "list"]);
    let took = started.elapsed();
    assert_eq!(code(&output), Some(3), "{output:?}");
    assert_eq!(error_name(&output), "hub_access");
    assert!(took < HUB_START_TIMEOUT, "took {took:?}");
    assert!(
        install.data.join("fake-hub.pid").exists(),
        "no Hub was started"
    );
}
