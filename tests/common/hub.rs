//! In-process opi-hub with scripted worker and its test helpers

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use opi_client::Client;
use opi_crash::{Durability, Temporary};
use opi_hub::{
    CatalogConfig, CommandDeadlines, EndpointConfig, HubServer, HubServerTask, HubTargetCatalog,
    OriginPolicy, RpcState, STATUS_POLL_INTERVAL, SupervisorConfig, TestAccess, TestHubAt,
    TlsStandIn, WorkerProgram,
};
use opi_protocol::{AccessKeyRecord, SessionId, SessionList, TargetTransport};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use super::{document, golden, hub_checkout, hub_paths, opi, temp_dir};

/// opi-hub supervisor wait bound
pub const HUB_DEADLINE: Duration = Duration::from_secs(5);
/// opi-hub refusal of an unattended force, its operator not opted in
pub const UNATTENDED_REFUSAL: &str =
    "unattended force_control needs a host opt-in: start opi-hub with --allow-unattended-takeover";
/// Stderr note after an unattended force is refused
pub const UNATTENDED_HINT: &str =
    "--yes sent the force as unattended; drop --yes to be asked instead";
/// Target used by the scripted probe
pub const TARGET: &str = "STM32F072RB";
/// Scripted target RAM base
pub const RAM: &str = "0x20000000";
/// Scripted target RAM base as a number
pub const RAM_BASE: u64 = 0x2000_0000;
/// F072 main flash base
pub const FLASH: &str = "0x08000000";
/// The chip the scripted scenarios read as
pub const SCENARIO_CHIP: &str = "stm32f030c8";

/// Four byte flash image file in dir
pub fn image(dir: &Path) -> PathBuf {
    let image = dir.join("image.bin");
    std::fs::write(&image, [0xde, 0xad, 0xbe, 0xef]).unwrap();
    image
}

pub fn scripted_worker() -> PathBuf {
    std::env::var_os("OPI_SCRIPTED_WORKER")
        .map(PathBuf::from)
        .expect("OPI_SCRIPTED_WORKER must point to the opi-scripted-worker built at the pinned opi-hub commit")
}

/// opi-hub with scripted worker, scenario first in args
pub async fn hub(args: &[&str]) -> HubServerTask {
    hub_with(scripted_worker(), args).await
}

/// opi-hub on one scenario with worker command log
pub async fn logging_hub(scenario: &str, log: &Path) -> HubServerTask {
    hub(&[scenario, "--command-log", log.to_str().unwrap()]).await
}

/// opi-hub with scripted worker, unattended takeover allowed
pub async fn opted_in_hub(args: &[&str]) -> HubServerTask {
    serve(
        RpcState::with_supervisor(worker_config(scripted_worker(), args), catalog())
            .with_unattended_takeover(true),
    )
    .await
}

/// opi-hub with given worker and args
pub async fn hub_with(worker: PathBuf, args: &[&str]) -> HubServerTask {
    serve(RpcState::with_supervisor(
        worker_config(worker, args),
        catalog(),
    ))
    .await
}

/// opi-hub that polls status, so it drains RTT
pub async fn polling_hub_with(worker: PathBuf, args: &[&str]) -> HubServerTask {
    hub_server(RpcState::with_supervisor(
        worker_config(worker, args),
        catalog(),
    ))
    .poll_status(STATUS_POLL_INTERVAL)
    .spawn()
    .await
    .unwrap()
}

/// Real hub on scripted worker polling status, scenario first in args
pub async fn polling_hub(args: &[&str]) -> HubServerTask {
    polling_hub_with(scripted_worker(), args).await
}

/// Polling hub in scripted rtt scenario, and its URL
pub async fn rtt_hub() -> (HubServerTask, String) {
    let hub = polling_hub(&["rtt"]).await;
    let url = url_of(&hub);
    (hub, url)
}

/// Running session controlled by a test client
pub async fn owned(url: &str) -> (Client, SessionId) {
    let owner = client(url, "gdb-user").await;
    let (session, _) = owner
        .attach("scripted-probe", Some(TARGET), None, false, None)
        .await
        .unwrap();
    let id = session.id();
    (owner, id)
}

/// Test hub worker queue capacity, not the opi-hub product default
pub const TEST_HUB_QUEUE_CAPACITY: usize = 4;

/// Test hub supervisor settings
pub fn worker_config(worker: PathBuf, args: &[&str]) -> SupervisorConfig {
    SupervisorConfig {
        program: WorkerProgram::scripted(worker, args),
        queue_capacity: TEST_HUB_QUEUE_CAPACITY,
        startup_timeout: HUB_DEADLINE,
        deadlines: CommandDeadlines::uniform(HUB_DEADLINE),
        max_restarts: 0,
        discovery_deadline: HUB_DEADLINE,
    }
}

/// opi-hub with scripted worker, its own deadlines and restart budget
pub async fn tuned_hub(
    args: &[&str],
    deadlines: CommandDeadlines,
    max_restarts: u32,
) -> HubServerTask {
    let mut config = worker_config(scripted_worker(), args);
    config.deadlines = deadlines;
    config.max_restarts = max_restarts;
    serve(RpcState::with_supervisor(config, catalog())).await
}

/// Pinned opi-hub target catalog
pub fn catalog() -> Arc<HubTargetCatalog> {
    // Catalog reads user folder only during load
    let user_targets = temp_dir();
    Arc::new(
        HubTargetCatalog::load(&CatalogConfig {
            user_target_dir: user_targets.path().to_path_buf(),
        })
        .unwrap(),
    )
}

/// opi-hub on one scenario with worker command log, its user target
/// dir holding the opi-hub F0 correction with an NVM region over its RAM
/// that fails `regions_overlap`, back with the hub and that file
pub async fn failing_user_file_hub(
    scenario: &str,
    log: &Path,
    user_targets: &Path,
) -> (HubServerTask, PathBuf) {
    let fixture = hub_checkout()
        .join("crates/opi-target-catalog/tests/fixtures/catalog/corrected-family.yaml");
    let correction = std::fs::read_to_string(fixture).unwrap();
    let anchor = "        cores: [main]\n";
    assert_eq!(correction.matches(anchor).count(), 1, "{correction}");
    let overlapping = correction.replacen(
        anchor,
        "        cores: [main]\n      - !Nvm\n        range:\n          start: 0x20000000\n          end: 0x20001000\n        cores: [main]\n",
        1,
    );
    std::fs::create_dir_all(user_targets).unwrap();
    let file = user_targets.join("stm32f0-correction.yaml");
    std::fs::write(&file, overlapping).unwrap();
    // The static checks run when the catalog loads
    let catalog = HubTargetCatalog::load(&CatalogConfig {
        user_target_dir: user_targets.to_path_buf(),
    })
    .unwrap();
    let args = [scenario, "--command-log", log.to_str().unwrap()];
    let state =
        RpcState::with_supervisor(worker_config(scripted_worker(), &args), Arc::new(catalog));
    (serve(state).await, file)
}

/// Name of the hub certificate file, private in opi-identity
pub const HUB_CERT_FILE: &str = "hub.crt";

/// Key file of each test hub URL, for a child opi-cli and test client
///
/// Test-only and grow-only, an entry lives until the process ends
static TEST_KEYS: Mutex<BTreeMap<String, PathBuf>> = Mutex::new(BTreeMap::new());

fn register_key(url: &str, key_file: PathBuf) {
    TEST_KEYS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(url.to_owned(), key_file);
}

/// Key file of a test hub URL, None for one not in the register
pub fn key_file_of(url: &str) -> Option<PathBuf> {
    TEST_KEYS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(url)
        .cloned()
}

/// TLS opi-hub builder on a free loopback port, own key folders
pub fn hub_server(state: RpcState) -> HubServer {
    HubServer::for_test(loopback(), OriginPolicy::default(), state).unwrap()
}

/// TLS opi-hub builder on free loopback port, access.key in `run_dir`
pub fn hub_server_in(state: RpcState, run_dir: &Path) -> HubServer {
    HubServer::for_test_in(loopback(), OriginPolicy::default(), state, run_dir).unwrap()
}

fn loopback() -> EndpointConfig {
    EndpointConfig::exact("127.0.0.1:0".parse().unwrap()).unwrap()
}

/// Serve opi-hub on free loopback port, its key registered
pub async fn serve(state: RpcState) -> HubServerTask {
    let hub = hub_server(state).spawn().await.unwrap();
    url_of(&hub);
    hub
}

/// opi-hub URL of an address
pub fn wss_url(addr: SocketAddr) -> String {
    format!("wss://{addr}")
}

/// opi-hub URL of a loopback port bound then closed, nothing answers
pub fn dead_wss_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    wss_url(listener.local_addr().unwrap())
}

/// Url of a served hub, its key file registered for the dial
pub fn url_of(hub: &HubServerTask) -> String {
    let at = TestHubAt::of(hub).unwrap();
    register_key(&at.url, at.key_file);
    at.url
}

/// Stand-in opi-hub, TLS on free loopback port, its key registered
pub async fn tls_listener() -> (TlsStandIn, String) {
    let stand_in = TlsStandIn::bind().await.unwrap();
    let url = stand_in.at.url.clone();
    register_key(&url, stand_in.at.key_file.clone());
    (stand_in, url)
}

/// Next client of a stand-in after TLS, a failed handshake skipped
///
/// The WebSocket accept is left to the caller task
pub async fn next_tls(stand_in: &TlsStandIn) -> impl AsyncRead + AsyncWrite + Unpin + Send + use<> {
    loop {
        if let Ok(stream) = stand_in.accept_tls().await {
            return stream;
        }
    }
}

/// opi-hub key in the run folder of a data root, so a dial gets there
pub fn run_folder_key(data: &Path) -> TestAccess {
    TestAccess::new(Some(&hub_paths(data).run_dir)).unwrap().0
}

/// Copy of a test hub's access.key in a private file the test owns
pub fn own_key_copy(url: &str, dir: &Path) -> PathBuf {
    let copy = dir.join("lab.key");
    write_key_file(&copy, &std::fs::read(key_file_of(url).unwrap()).unwrap());
    copy
}

/// Certificate PEM in an access.key
pub fn key_cert(key_file: &Path) -> Vec<u8> {
    key_record(key_file).cert.into_bytes()
}

/// Key file rewritten to hold another certificate, its token kept
pub fn swap_key_cert(key_file: &Path, cert_pem: &[u8]) {
    let mut record = key_record(key_file);
    record.cert = String::from_utf8(cert_pem.to_vec()).unwrap();
    write_key_file(key_file, &serde_json::to_vec(&record).unwrap());
}

fn key_record(key_file: &Path) -> AccessKeyRecord {
    serde_json::from_slice(&std::fs::read(key_file).unwrap()).unwrap()
}

/// Private file, as a key file opi-cli accepts must be
fn write_key_file(path: &Path, key: &[u8]) {
    opi_crash::write_private_atomic(path, key, Temporary::Fixed, Durability::Plain).unwrap();
}

/// PEM certificate fingerprint, 64 digits, made here, not by opi-cli
pub fn pin_text(cert_pem: &[u8]) -> String {
    opi_identity::pin_of_pem(cert_pem)
        .unwrap()
        .to_string()
        .replace(':', "")
}

/// Run opi-cli on opi-hub url off runtime so the hub keeps serving
pub async fn opi_at(url: &str, words: &[&str]) -> Output {
    opi_hub_env(url, words, &[]).await
}

/// Attach session and return its id
pub async fn attach(url: &str, extra: &[&str]) -> String {
    let mut words = vec!["--json", "session", "attach", "--target", TARGET];
    words.extend(extra);
    let output = opi_at(url, &words).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    document(&output)["result"]["status"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Run opi-cli against opi-hub url with the caller kept hub data dir
pub async fn opi_kept(url: &str, data: &Path, words: &[&str]) -> Output {
    opi_hub_env(url, words, &[("OPI_HUB_DATA_DIR", data.to_str().unwrap())]).await
}

/// Run opi-cli against opi-hub url off runtime with env overrides
async fn opi_hub_env(url: &str, words: &[&str], env: &[(&str, &str)]) -> Output {
    let mut args = vec!["--hub", url];
    args.extend(words);
    opi_off_runtime(&args, env).await
}

/// Run opi-cli off the runtime, so an in-process hub keeps serving
pub async fn opi_off_runtime(args: &[&str], vars: &[(&str, &str)]) -> Output {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let vars: Vec<(String, String)> = vars
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let vars: Vec<(&str, &str)> = vars.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        opi(&args, &vars)
    })
    .await
    .unwrap()
}

pub fn code(output: &Output) -> Option<i32> {
    output.status.code()
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// Test-owned client acting as GDB or TUI
pub async fn client(url: &str, name: &str) -> Client {
    let mut options = opi_client::Options::default();
    name.clone_into(&mut options.name);
    let key_file = key_file_of(url)
        .unwrap_or_else(|| panic!("test Hub {url} is not in TEST_KEYS (tests/common/hub.rs)"));
    Box::pin(opi_client::connect_key_file(url, &key_file, options))
        .await
        .unwrap()
}

/// Session with no controller, opener closes at once
pub async fn unowned_session(
    url: &str,
    target: &str,
    transport: Option<TargetTransport>,
    halt: bool,
) -> SessionId {
    let opener = client(url, "opener").await;
    let (session, _) = opener
        .attach("scripted-probe", Some(target), transport, halt, None)
        .await
        .unwrap();
    let id = session.id();
    opener.close().await;
    id
}

/// Session controller name from session list
pub async fn controller(client: &Client, id: SessionId) -> Option<String> {
    let sessions = client.call::<SessionList>(()).await.unwrap().sessions;
    let status = sessions
        .iter()
        .find(|status| status.session_id == id)
        .unwrap();
    status
        .controller
        .as_ref()
        .map(|owner| owner.client_id.clone().unwrap_or_default())
}

/// Scripted worker command log, one command per line
pub fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Mask per-run ids, times, GDB port and origin client
///
/// Origin client id is the OS user name, other client ids stay
pub fn normalized(value: Value) -> Value {
    match value {
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .map(|(name, member)| {
                    let member = match name.as_str() {
                        "operation_id" | "event_seq" | "connection_id" | "time_ms"
                        | "duration_ms" | "since_ms" => {
                            json!(0)
                        }
                        "session_id" if !member.is_null() => json!("sess-<id>"),
                        "gdb_address" => gdb_address(member),
                        "origin" => origin(member),
                        _ => normalized(member),
                    };
                    (name, member)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(normalized).collect()),
        Value::String(text) => Value::String(without_ids(&text)),
        other => other,
    }
}

/// Mask GDB door port the OS picks
pub fn gdb_address(value: Value) -> Value {
    match value {
        Value::String(address) => match address.rsplit_once(':') {
            Some((host, _)) => json!(format!("{host}:<port>")),
            None => Value::String(address),
        },
        other => other,
    }
}

fn origin(value: Value) -> Value {
    match normalized(value) {
        Value::Object(mut members) => {
            if members.contains_key("client_id") {
                members.insert("client_id".to_owned(), json!("<client>"));
            }
            Value::Object(members)
        }
        other => other,
    }
}

/// Mask session ids, prefix and 32 hex digits
pub fn without_ids(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("sess-") {
        out.push_str(&rest[..at]);
        let digits = &rest[at + 5..];
        let hex = digits
            .bytes()
            .take(32)
            .filter(u8::is_ascii_hexdigit)
            .count();
        if hex == 32 {
            out.push_str("sess-<id>");
            rest = &digits[32..];
        } else {
            out.push_str("sess-");
            rest = digits;
        }
    }
    out.push_str(rest);
    out
}

/// Pin normalized document as fixture file
pub fn pin(fixture: &str, document: Value) {
    golden(
        &format!("tests/fixtures/{fixture}.json"),
        &format!(
            "{}\n",
            serde_json::to_string_pretty(&normalized(document)).unwrap()
        ),
    );
}

/// Scripted WebSocket opi-hub on a free loopback port
///
///   budgets: FROZEN call budgets, else the shape before them
///   answers: reply members per method, repeats answer in turn
///            (last one stays), null drops the connection
///            and the unanswered value never answers
pub async fn scripted_hub(budgets: bool, answers: Vec<(&'static str, Value)>) -> String {
    recording_hub(budgets, answers).await.0
}

/// Requests a scripted hub got, in order of arrival
pub type Requests = Arc<std::sync::Mutex<Vec<Value>>>;

/// Scripted hub as `scripted_hub`, also handing back its requests
pub async fn recording_hub(
    budgets: bool,
    answers: Vec<(&'static str, Value)>,
) -> (String, Requests) {
    scripted_with(budgets, in_turn(answers), None).await
}

/// Pinging recording hub with budgets, so client silence never ends
pub async fn pinging_hub(answers: Vec<(&'static str, Value)>) -> (String, Requests) {
    scripted_with(true, in_turn(answers), Some(PING_EVERY)).await
}

/// Ping gap of a pinging hub, well under the client 60 s silence
const PING_EVERY: Duration = Duration::from_secs(5);

/// Pinging recording hub whose RTT answers are per method and channel
pub async fn channel_hub(answers: Vec<(&'static str, u32, Value)>) -> (String, Requests) {
    let mut channels = std::collections::BTreeMap::<u32, Vec<_>>::new();
    for (method, channel, answer) in answers {
        channels.entry(channel).or_default().push((method, answer));
    }
    let channels: std::collections::BTreeMap<_, _> = channels
        .into_iter()
        .map(|(channel, answers)| (u64::from(channel), in_turn(answers)))
        .collect();
    let answer = move |request: &Value| {
        let channel = request["params"]["channel"].as_u64().unwrap_or(0);
        let answer = channels
            .get(&channel)
            .and_then(|answers| answers(request))?;
        if answer != quiet() {
            return Some(answer);
        }
        let wait = Duration::from_millis(request["params"]["wait_ms"].as_u64().unwrap_or(0));
        Some(late(&[], wait, &rtt_text("", 0)))
    };
    scripted_with(true, answer, Some(PING_EVERY)).await
}

/// Channel hub read answer of no text, once the read's own wait is over
pub fn quiet() -> Value {
    json!("quiet")
}

/// Answers per method, repeats in turn
fn in_turn(
    answers: Vec<(&'static str, Value)>,
) -> impl Fn(&Value) -> Option<Value> + Send + Sync + 'static {
    let answers = std::sync::Mutex::new(answers);
    move |request| next_answer(&answers, request["method"].as_str().unwrap_or_default())
}

// Body of the recording Hubs, ping gap if any
async fn scripted_with(
    budgets: bool,
    answers: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static,
    ping: Option<Duration>,
) -> (String, Requests) {
    use opi_protocol::{HubNegotiateResult, RPC_API_VERSION};

    let negotiate = if budgets {
        accepted()
    } else {
        serde_json::to_value(HubNegotiateResult::for_client(RPC_API_VERSION)).unwrap()
    };
    let requests = Requests::default();
    let seen = Arc::clone(&requests);
    let url = stub_loop(
        move |request| {
            seen.lock().unwrap().push(request.clone());
            let method = request["method"].as_str().unwrap_or_default();
            match answers(request) {
                Some(Value::Null) => Reply::Drop,
                Some(answer) if answer == unanswered() => Reply::Silent,
                Some(answer) if answer.get(HOLD).is_some() => {
                    let late = answer[AFTER_MS]
                        .as_u64()
                        .map(|after| (Duration::from_millis(after), answer[ANSWER].clone()));
                    Reply::Hold(answer[HOLD].as_array().cloned().unwrap_or_default(), late)
                }
                Some(answer) if answer.get(LATER).is_some() => Reply::Watch(
                    answer[ANSWER].clone(),
                    answer[LATER].as_array().cloned().unwrap_or_default(),
                ),
                Some(answer) => Reply::Answer(answer),
                // Scripted negotiate answer wins over this one
                None if method == "hub.negotiate" => Reply::Answer(json!({"result": negotiate})),
                None => Reply::Answer(json!({"error": {"code": -32601,
                    "message": "method not found",
                    "data": {"code": "method_not_found", "action": "fix_request",
                        "target_state_uncertain": false, "origin": "request"}}})),
            }
        },
        Vec::new(),
        Duration::ZERO,
        ping,
    )
    .await;
    (url, requests)
}

/// Methods the stub saw, in order
pub fn methods(seen: &std::sync::Mutex<Vec<Value>>) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|request| request["method"].as_str().unwrap().to_owned())
        .collect()
}

/// Every request of method the stub saw, in order
fn requests_of(seen: &std::sync::Mutex<Vec<Value>>, method: &str) -> Vec<Value> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|request| request["method"] == method)
        .cloned()
        .collect()
}

/// Params of every request of method the stub saw, in order
pub fn params_of(seen: &std::sync::Mutex<Vec<Value>>, method: &str) -> Vec<Value> {
    requests_of(seen, method)
        .into_iter()
        .map(|mut request| request["params"].take())
        .collect()
}

/// Connection number of each request of method the stub saw, in order
pub fn connections_of(seen: &std::sync::Mutex<Vec<Value>>, method: &str) -> Vec<u64> {
    requests_of(seen, method)
        .iter()
        .map(|request| request[STUB_CONNECTION].as_u64().unwrap())
        .collect()
}

/// Request member the stub writes, its connection number from 0
pub const STUB_CONNECTION: &str = "stub_connection";

/// Wait until the stub saw count requests of method, bounded
pub async fn requested(seen: &Requests, method: &str, count: usize) {
    requested_within(seen, method, count, super::LINE_BOUND).await;
}

/// Wait until the stub saw count requests of method, within bound
pub async fn requested_within(seen: &Requests, method: &str, count: usize, bound: Duration) {
    let started = std::time::Instant::now();
    while methods(seen).iter().filter(|name| *name == method).count() < count {
        assert!(
            started.elapsed() < bound,
            "no {count} {method} requests: {:?}",
            methods(seen)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Scripted answer of a request the hub reads and never answers
pub fn unanswered() -> Value {
    json!({"unanswered": true})
}

/// Scripted answer: these notifications, then no reply
pub fn hold(events: &[Value]) -> Value {
    json!({ HOLD: events })
}

/// Scripted answer: these notifications, then answer after the gap
pub fn late(events: &[Value], after: Duration, answer: &Value) -> Value {
    let after = u64::try_from(after.as_millis()).unwrap();
    json!({ HOLD: events, AFTER_MS: after, ANSWER: answer })
}

/// Members of the hold and late answers
const HOLD: &str = "hold";
const AFTER_MS: &str = "after_ms";
const ANSWER: &str = "answer";

/// Scripted session.subscribe answer, then these on its connection
///
/// Notifications and markers in order, each marker as it says
pub fn watched(later: &[Value]) -> Value {
    json!({ ANSWER: subscribed(), LATER: later })
}

/// Marker: wait until any connection of the stub logged what
pub fn upon(what: &str) -> Value {
    json!({ UPON: what })
}

/// Marker: wait the gap
pub fn pause(gap: Duration) -> Value {
    json!({ PAUSE_MS: u64::try_from(gap.as_millis()).unwrap() })
}

/// Marker: ping named what, its answer recorded as a request seen
///
/// opi-cli answers in read order, so it then has read all sent before
pub fn pinged(what: &str) -> Value {
    json!({ PINGED: what })
}

/// Marker: close the connection
pub fn closing() -> Value {
    json!({ CLOSING: true })
}

/// Logged when a connection that sent a flash request ends
pub const FLASH_CLOSED: &str = "flash connection closed";

/// Members of the watched answer and its markers
const LATER: &str = "later";
const UPON: &str = "upon";
const PAUSE_MS: &str = "pause_ms";
const PINGED: &str = "pinged";
const CLOSING: &str = "closing";

/// Operation id of the scripted flash
pub const OPERATION_ID: u64 = 7;

/// `session.operation` of scripted flash, more holds error or summary
pub fn flash_operation(kind: &str, phase: &str, connection_id: u64, more: Value) -> Value {
    let mut params = json!({"event_seq": 2, "session_id": STUB_SESSION, "phase": phase,
        "operation": {"kind": kind, "operation_id": OPERATION_ID},
        "origin": {"client_id": "cli", "connection_id": connection_id}});
    if let (Value::Object(params), Value::Object(more)) = (&mut params, more) {
        params.extend(more);
    }
    notification("session.operation", &params)
}

/// Stop data of a cancel before writing began
pub fn clean_stop() -> Value {
    json!({"code": "cancelled", "action": "stop", "target_state_uncertain": false})
}

/// Stop data of a deadline stop: not uncertain, retry later
pub fn deadline_stop() -> Value {
    json!({"code": "deadline_exceeded", "action": "retry_later", "target_state_uncertain": false})
}

/// `flash.progress` of the scripted session in stage program
pub fn flash_progress(seq: u64, operation_id: u64, done: u64, total: u64) -> Value {
    notification(
        "flash.progress",
        &json!({"event_seq": seq, "session_id": STUB_SESSION,
            "operation_id": operation_id, "stage": "program",
            "bytes_done": done, "total_bytes": total}),
    )
}

/// opi-hub notice that the subscription lost events first to last
pub fn overflowed(first: u64, last: u64) -> Value {
    notification(
        "session.subscription_overflowed",
        &json!({"lost": {"first_event_seq": first, "last_event_seq": last},
                "sessions": [],
                "other_sessions": {"halts": {}, "recoveries": 0}}),
    )
}

// Next scripted answer for a method, the last one kept
fn next_answer(
    answers: &std::sync::Mutex<Vec<(&'static str, Value)>>,
    method: &str,
) -> Option<Value> {
    let mut answers = answers.lock().unwrap();
    let at: Vec<usize> = answers
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| *name == method)
        .map(|(index, _)| index)
        .collect();
    match at.as_slice() {
        [] => None,
        [only] => Some(answers[*only].1.clone()),
        [first, ..] => Some(answers.remove(*first).1),
    }
}

/// Lines of a stderr that are warnings
pub fn warning_lines(output: &Output) -> Vec<String> {
    stderr(output)
        .lines()
        .filter(|line| line.starts_with("opi: warning:"))
        .map(str::to_owned)
        .collect()
}

/// Lines of a stderr that are the budgets warning
pub fn warnings(output: &Output) -> usize {
    warning_lines(output).len()
}

/// Accepting hub.negotiate result with the FROZEN call budgets
pub fn accepted() -> Value {
    use opi_protocol::{HubBounds, HubNegotiateResult, RPC_API_VERSION};

    let accepted =
        HubNegotiateResult::for_client(RPC_API_VERSION).with_budgets(&HubBounds::FROZEN.budgets());
    serde_json::to_value(accepted).unwrap()
}

/// Flash idle of a short flash budget, a test value
pub const SHORT_FLASH_IDLE_MS: u64 = 500;

/// Accepting hub.negotiate result whose flash calls time out soon
///
/// Flash idle short and no added time, so a silent flash call ends at
/// the idle plus the client slack
pub fn short_flash_negotiate() -> Value {
    let mut negotiate = accepted();
    for budget in negotiate["budgets"]["methods"].as_array_mut().unwrap() {
        if let Some(flash) = budget.get_mut("flash") {
            flash["idle_override_ms"] = json!(SHORT_FLASH_IDLE_MS);
            flash["added_ms"] = json!(0);
        }
    }
    negotiate
}

/// Debug reset budget of a short negotiate, a test value
const SHORT_RESET_BUDGET_MS: u64 = 500;

/// Accepting hub.negotiate result, debug.reset calls time out soon
///
/// A silent reset ends at the budget plus the client slack
pub fn short_reset_negotiate() -> Value {
    let mut negotiate = accepted();
    let methods = negotiate["budgets"]["methods"].as_array_mut().unwrap();
    let reset = methods
        .iter_mut()
        .find(|budget| budget["method"] == "debug.reset")
        .unwrap();
    reset["budget_ms"] = json!(SHORT_RESET_BUDGET_MS);
    negotiate
}

/// hub.negotiate result of a hub that speaks another API version
pub fn other_version() -> Value {
    json!({"accepted": false, "api_version": "9.1.0", "min_client_api_version": "9.0.0"})
}

/// Fake hub answer granting control
pub fn control_granted() -> Value {
    json!({"role": "controller", "connection_id": 1, "client_id": "cli"})
}

/// Flash outcome word the contract does not have
pub const UNKNOWN_OUTCOME: &str = "written_unchecked";

/// Scripted `flash.program` answer, outcome word and opi-hub warnings
pub fn flash_answer(outcome: &str, warnings: &[&str]) -> Value {
    json!({"result": {"operation_id": OPERATION_ID, "outcome": outcome, "warnings": warnings}})
}

/// Scripted session answers of one flash on an unowned halted session
pub fn session_answers() -> Vec<(&'static str, Value)> {
    let status = json!({
        "session_id": STUB_SESSION, "run_state": "halted", "controller": null,
        "target": {"probe_rs_target": TARGET, "transport": "swd", "provenance": "user"},
        "target_epoch": 1, "stop_reason": null, "detached_reason": null,
    });
    let mut answers = listing(&[status]);
    answers.extend([("session.subscribe", subscribed())]);
    answers.extend(control_answers());
    answers.extend(upload_answers());
    answers
}

/// Upload number the scripted hub gives
pub const STUB_UPLOAD: u64 = 7;

/// Scripted answers of one upload: a file goes up in pieces before a flash or load
fn upload_answers() -> [(&'static str, Value); 3] {
    [
        (
            "upload.create",
            json!({"result": {"upload_id": STUB_UPLOAD}}),
        ),
        // The length is the client's next offset only; the scripted hub checks none
        ("upload.append", json!({"result": {"length": 4}})),
        (
            "upload.discard",
            json!({"result": {"upload_id": STUB_UPLOAD}}),
        ),
    ]
}

/// Scripted answers: this negotiate, the session answers, then these
pub fn negotiated_session_answers(
    negotiate: &Value,
    more: &[(&'static str, Value)],
) -> Vec<(&'static str, Value)> {
    let mut answers = vec![("hub.negotiate", json!({"result": negotiate}))];
    answers.extend(session_answers());
    answers.extend_from_slice(more);
    answers
}

/// Subscribe answer with an empty snapshot
fn subscribed() -> Value {
    json!({"result": {"generated_at_ms": 1, "event_seq": 1, "sessions": []}})
}

/// Scripted answers granting control, then releasing it
pub fn control_answers() -> [(&'static str, Value); 2] {
    [
        (
            "session.acquire_control",
            json!({"result": control_granted()}),
        ),
        (
            "session.release_control",
            json!({"result": {"released": true}}),
        ),
    ]
}

/// Detach result whose target state is known
pub fn released_halted() -> Value {
    json!({
        "ok": true, "operation_id": 3, "initial_state": "halted",
        "resulting_state": "halted", "outcome": "released_halted",
        "target_state_uncertain": false,
    })
}

/// Session id of the one fake hub session
pub const STUB_SESSION: &str = "sess-0000000000000000000000000000002a";

/// Fake hub on free loopback port
///
///   negotiate: negotiate result
///   answers:   reply members per method, else one free session
pub async fn fake_hub(negotiate: Value, answers: Vec<(&'static str, Value)>) -> String {
    fake_hub_with_events(negotiate, answers, Vec::new(), Duration::ZERO).await
}

/// Fake hub that sends events after subscribe
///
///   events: method and params per notification
///   pace:   gap between notifications
pub async fn fake_hub_with_events(
    negotiate: Value,
    answers: Vec<(&'static str, Value)>,
    events: Vec<(&'static str, Value)>,
    pace: Duration,
) -> String {
    serve_fake(negotiate, answers, events, pace, None).await
}

/// Stub hub answering every call after negotiate with a binary frame
pub async fn binary_frame_hub() -> String {
    stub_loop(
        |request| {
            if request["method"] == "hub.negotiate" {
                Reply::Answer(json!({"result": accepted()}))
            } else {
                Reply::Binary
            }
        },
        Vec::new(),
        Duration::ZERO,
        None,
    )
    .await
}

/// Fake hub that sends a close frame instead of answering one method
pub async fn closing_hub(close_on: &'static str) -> String {
    serve_fake(
        accepted(),
        Vec::new(),
        Vec::new(),
        Duration::ZERO,
        Some(close_on),
    )
    .await
}

async fn serve_fake(
    negotiate: Value,
    answers: Vec<(&'static str, Value)>,
    events: Vec<(&'static str, Value)>,
    pace: Duration,
    close_on: Option<&'static str>,
) -> String {
    let status = stub_status("halted", &Value::Null);
    stub_loop(
        move |request| {
            let method = request["method"].as_str().unwrap_or_default();
            if close_on == Some(method) {
                return Reply::Close;
            }
            Reply::Answer(match answers.iter().find(|(name, _)| *name == method) {
                Some((_, answer)) => answer.clone(),
                None => match method {
                    "hub.negotiate" => json!({"result": negotiate}),
                    "session.list" => json!({"result": {"sessions": [status]}}),
                    "session.subscribe" => json!({"result": {"generated_at_ms": 1,
                        "event_seq": 1, "sessions": [{"status": status,
                        "capabilities": capabilities()}]}}),
                    "session.acquire_control" => json!({"result": control_granted()}),
                    _ => json!({"result": null}),
                },
            })
        },
        events,
        pace,
        None,
    )
    .await
}

/// What a stub hub does with one request
enum Reply {
    /// Reply members, id and jsonrpc added
    Answer(Value),
    /// Close frame instead of a reply
    Close,
    /// One binary frame instead of a reply
    Binary,
    /// Connection dropped without a reply
    Drop,
    /// No reply, the connection reads on
    Silent,
    /// These notifications, then the answer after the gap, else silence
    Hold(Vec<Value>, Option<(Duration, Value)>),
    /// Reply members, then these notifications and markers in turn
    Watch(Value, Vec<Value>),
}

/// Methods all connections of one stub got, and flash connection ends
#[derive(Default)]
struct HubLog {
    lines: std::sync::Mutex<Vec<String>>,
    added: tokio::sync::Notify,
}

impl HubLog {
    fn add(&self, line: &str) {
        self.lines.lock().unwrap().push(line.to_owned());
        self.added.notify_waiters();
    }

    /// Wait until the log holds line
    async fn holds(&self, line: &str) {
        loop {
            let added = self.added.notified();
            tokio::pin!(added);
            added.as_mut().enable();
            if self.lines.lock().unwrap().iter().any(|held| held == line) {
                return;
            }
            added.await;
        }
    }
}

/// Logs `FLASH_CLOSED` when a connection that sent a flash ends
struct FlashEnd {
    log: Arc<HubLog>,
    sent: bool,
}

impl Drop for FlashEnd {
    fn drop(&mut self) {
        if self.sent {
            self.log.add(FLASH_CLOSED);
        }
    }
}

/// Wait for the marker at the front of later, a notification at once
///
/// paused keeps the pause deadline, so a ping does not restart it
async fn due(next: &Value, paused: &mut Option<tokio::time::Instant>, log: &HubLog) {
    if let Some(what) = next[UPON].as_str() {
        log.holds(what).await;
    } else if let Some(gap) = next[PAUSE_MS].as_u64() {
        let until =
            *paused.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_millis(gap));
        tokio::time::sleep_until(until).await;
    }
}

/// Next ping tick, never without pings
async fn ticked(pings: &mut Option<tokio::time::Interval>) {
    match pings {
        Some(pings) => {
            pings.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Stub hub frame loop on a free loopback port
///
///   reply:  what to do with each request
///   events: notifications after the session.subscribe reply
///   pace:   gap between notifications
///   ping:   gap between WebSocket pings, none without
async fn stub_loop<F>(
    reply: F,
    events: Vec<(&'static str, Value)>,
    pace: Duration,
    ping: Option<Duration>,
) -> String
where
    F: Fn(&Value) -> Reply + Send + Sync + 'static,
{
    let reply = Arc::new(reply);
    let events = Arc::new(events);
    let log = Arc::new(HubLog::default());
    let (listener, url) = tls_listener().await;
    tokio::spawn(async move {
        for connection in 0_u64.. {
            let stream = next_tls(&listener).await;
            let stub = Stub {
                reply: Arc::clone(&reply),
                events: Arc::clone(&events),
                pace,
                ping,
                log: Arc::clone(&log),
            };
            tokio::spawn(stub.serve(stream, connection));
        }
    });
    url
}

/// What every connection of one stub hub shares
struct Stub<F> {
    reply: Arc<F>,
    events: Arc<Vec<(&'static str, Value)>>,
    pace: Duration,
    ping: Option<Duration>,
    log: Arc<HubLog>,
}

impl<F: Fn(&Value) -> Reply> Stub<F> {
    /// Record the name of an answered ping, an interval ping has none
    fn ponged(&self, what: &[u8]) {
        if !what.is_empty() {
            // Reply unused, the stub records what it is asked
            let what = String::from_utf8_lossy(what);
            let _ = (self.reply)(&json!({"method": what}));
        }
    }

    /// Frame loop of one connection, numbered from 0 in accept order
    async fn serve<S: AsyncRead + AsyncWrite + Unpin>(self, stream: S, connection: u64) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let mut pings = self.ping.map(tokio::time::interval);
        let mut flash_end = FlashEnd {
            log: Arc::clone(&self.log),
            sent: false,
        };
        let mut later = std::collections::VecDeque::<Value>::new();
        let mut paused = None;
        loop {
            let message = tokio::select! {
                message = socket.next() => message,
                () = ticked(&mut pings) => {
                    if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return;
                    }
                    continue;
                }
                () = due(later.front().unwrap_or(&Value::Null), &mut paused, &self.log),
                    if !later.is_empty() => {
                    paused = None;
                    if sent_later(&mut socket, later.pop_front().unwrap()).await {
                        continue;
                    }
                    return;
                }
            };
            let Some(Ok(message)) = message else {
                return;
            };
            if let Message::Pong(what) = &message {
                self.ponged(what);
            }
            let Message::Text(text) = message else {
                continue;
            };
            let mut request: Value = serde_json::from_str(&text).unwrap();
            request[STUB_CONNECTION] = json!(connection);
            let method = request["method"].as_str().unwrap_or_default();
            flash_end.sent |= matches!(method, "flash.program" | "flash.verify" | "flash.erase");
            self.log.add(method);
            let mut answer = match (self.reply)(&request) {
                Reply::Answer(answer) => answer,
                Reply::Watch(answer, steps) => {
                    later.extend(steps);
                    answer
                }
                Reply::Close => {
                    socket.close(None).await.ok();
                    return;
                }
                Reply::Binary => {
                    if socket.send(Message::binary(vec![0_u8])).await.is_err() {
                        return;
                    }
                    continue;
                }
                Reply::Drop => {
                    // TLS ends cleanly, then the socket: as a plain TCP drop did
                    let _ = socket.get_mut().shutdown().await;
                    return;
                }
                Reply::Silent => continue,
                Reply::Hold(events, late) => {
                    for event in events {
                        if socket.send(Message::text(event.to_string())).await.is_err() {
                            return;
                        }
                    }
                    let Some((after, answer)) = late else {
                        continue;
                    };
                    tokio::time::sleep(after).await;
                    answer
                }
            };
            answer["jsonrpc"] = json!("2.0");
            answer["id"] = request["id"].clone();
            if socket
                .send(Message::text(answer.to_string()))
                .await
                .is_err()
            {
                return;
            }
            if request["method"] == "session.subscribe" {
                for (method, params) in self.events.iter() {
                    let event = notification(method, params);
                    if socket.send(Message::text(event.to_string())).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(self.pace).await;
                }
            }
        }
    }
}

/// Send a due notification or close at a marker, false when it ends
async fn sent_later<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    next: Value,
) -> bool {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    if next.get(CLOSING).is_some() {
        socket.close(None).await.ok();
        return false;
    }
    if let Some(what) = next.get(PINGED).and_then(Value::as_str) {
        let ping = Message::Ping(what.to_owned().into());
        return socket.send(ping).await.is_ok();
    }
    next.get("method").is_none() || socket.send(Message::text(next.to_string())).await.is_ok()
}

/// JSON-RPC notification of one scripted event
pub fn notification(method: &str, params: &Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// session.list and session.status answers for these statuses
pub fn listing(statuses: &[Value]) -> Vec<(&'static str, Value)> {
    vec![
        ("session.list", json!({"result": {"sessions": statuses}})),
        ("session.status", json!({"result": statuses[0]})),
    ]
}

/// GDB 4-byte block read events 1 ms apart in one fold
pub fn gdb_block_reads(count: u64) -> Vec<(&'static str, Value)> {
    let origin = json!({"connection_id": 9, "client_id": null, "kind": "gdb"});
    (0..count)
        .flat_map(|index| {
            let operation = json!({"kind": "debug.read_memory", "operation_id": index + 1});
            let time = 1_000 + 2 * index;
            [
                json!({"event_seq": 2 * index + 2, "time_ms": time, "session_id": STUB_SESSION,
                    "operation": operation, "phase": "issued", "origin": origin,
                    "summary": {"address": RAM_BASE + 4 * index, "length": 4}}),
                json!({"event_seq": 2 * index + 3, "time_ms": time + 1,
                    "session_id": STUB_SESSION, "operation": operation, "phase": "result",
                    "origin": origin, "duration_ms": 1}),
            ]
        })
        .map(|params| ("session.operation", params))
        .collect()
}

/// Fake hub session status
pub fn stub_status(run_state: &str, detached_reason: &Value) -> Value {
    json!({
        "session_id": STUB_SESSION, "run_state": run_state, "controller": null,
        "target": null, "target_epoch": 1,
        "stop_reason": null, "detached_reason": detached_reason,
        "gdb_address": null, "gdb_port_fallback": false,
    })
}

/// Capabilities in pinned hub shape
pub fn capabilities() -> Value {
    json!({
        "debug": true, "flash": true, "hardware_breakpoints": true,
        "software_breakpoints": false, "watchpoints": true, "trace": false, "swd": true,
        "jtag": false, "attach_under_reset": true, "hardware_breakpoint_count": 4,
        "max_memory_block_bytes": 4096,
    })
}

/// probe.list answer with the one scripted probe
pub fn one_probe() -> Value {
    json!({"result": {"probes": [{
        "selector": "scripted-probe", "serial": "SCRIPTED",
        "firmware_version": null,
        "capabilities": [], "kind": "cmsis_dap",
        "session_id": null, "attaching": false, "access": "allowed"}]}})
}

/// Scripted answer of an empty RTT subscribe
pub fn rtt_subscribed() -> Value {
    json!({"result": {"channel": 0, "channels": [], "epoch": 1}})
}

/// Scripted RTT read answer of text, cursor after it
pub fn rtt_text(text: &str, next: u64) -> Value {
    rtt_text_stopped(text, next, "idle")
}

/// Scripted RTT read answer of text that stopped on the word given
pub fn rtt_text_stopped(text: &str, next: u64, stopped: &str) -> Value {
    json!({"result": {"text": text, "next": next, "lost": 0, "epoch": 1,
        "stopped": stopped, "attached": true}})
}

/// Scripted RTT read refusal of a session the hub does not know
pub fn unknown_session() -> Value {
    json!({"error": {"code": -32019, "message": "unknown session",
        "data": {"code": "unknown_session"}}})
}

/// Scripted `invalid_state` refusal with reason and action
pub fn state_refusal(reason: &str, action: &str) -> Value {
    json!({"error": {"code": -32012, "message": "invalid state",
        "data": {"code": reason, "action": action,
            "target_state_uncertain": false, "origin": "hub"}}})
}

/// Scripted RTT read refusal of a session a probe loss detached
pub fn session_detached() -> Value {
    state_refusal("session_detached", "reattach")
}

/// Stop cause text of the stopping stub notice
pub const RTT_STOP_CAUSE: &str = "forced=false by signal authority=none";

/// Close server side as a stopping hub does, 1001 `hub stopping`
pub async fn close_stopping<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
) {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    let frame = CloseFrame {
        code: CloseCode::Away,
        reason: "hub stopping".into(),
    };
    socket.close(Some(frame)).await.ok();
    while let Some(Ok(_)) = socket.next().await {}
}

/// `hub.stopping` of a signalled hub naming the stub session
pub fn hub_stopping() -> Value {
    notification(
        "hub.stopping",
        &json!({"stop": {"forced": false, "caller": {"kind": "signal"}, "authority": "none"},
            "sessions": [STUB_SESSION]}),
    )
}

/// Stub hub whose first RTT read gives text and whose second is cut:
/// every connection gets `hub.stopping` for the stub session, then
/// closes as a stopping hub does, control granted, requests kept
pub async fn stopping_rtt_hub() -> (String, Requests) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (listener, url) = tls_listener().await;
    let requests = Requests::default();
    let seen = Arc::clone(&requests);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let stream = next_tls(&listener).await;
            let seen = Arc::clone(&seen);
            let stop = stop.clone();
            let mut stopped = stopped.clone();
            let reads = Arc::clone(&reads);
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                loop {
                    let message = tokio::select! {
                        _ = stopped.changed() => {
                            let notice = hub_stopping();
                            socket.send(Message::text(notice.to_string())).await.ok();
                            close_stopping(socket).await;
                            return;
                        }
                        message = socket.next() => message,
                    };
                    let Some(Ok(Message::Text(text))) = message else {
                        return;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    seen.lock().unwrap().push(request.clone());
                    let [acquired, released] = control_answers();
                    let mut reply = match request["method"].as_str().unwrap_or_default() {
                        "hub.negotiate" => json!({"result": accepted()}),
                        "rtt.subscribe" => rtt_subscribed(),
                        "session.acquire_control" => acquired.1,
                        "session.release_control" => released.1,
                        "rtt.read"
                            if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 =>
                        {
                            rtt_text("tick 0\n", 7)
                        }
                        "rtt.read" => {
                            stop.send_replace(true);
                            continue;
                        }
                        _ => json!({"error": {"code": -32601, "message": "method not found"}}),
                    };
                    reply["jsonrpc"] = json!("2.0");
                    reply["id"] = request["id"].clone();
                    if socket.send(Message::text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, requests)
}
