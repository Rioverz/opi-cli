//! Flash program and erase options on a scripted hub: what is asked, what is refused, what is sent

mod common;

use std::process::Output;
use std::time::{Duration, Instant};

use common::hub::{
    FLASH_CLOSED, OPERATION_ID, Requests, TARGET, accepted, code, control_granted, flash_answer,
    flash_operation, late, notification, params_of, pinging_hub, recording_hub, requested,
    session_answers, stderr, stdout, unanswered, upon, watched,
};
use common::{
    SIGNAL_MARGIN, document, elf_with, ended_within, opi, opi_command, own_process_group, temp_dir,
};
use opi_protocol::HubBounds;
use serde_json::{Value, json};

/// Sector of the range erase tests
const START: u64 = 0x081E_0000;
const END: u64 = 0x0820_0000;
/// Ordinary flash step of the session, far below its chip erase step
const STEP_MS: u64 = 1000;
const CHIP_STEP_MS: u64 = 21_000;
/// Line every whole erase asks with, as no hub can tell which region holds settings
const SETTINGS: &str = "chip settings, such as boot or read protection";
/// Start of an unnamed region, all a user can be shown of it
const UNNAMED: &str = "10001000";

/// Flash a full erase covers, one region unnamed and one never erased
fn regions() -> Value {
    json!([
        {"start": 0x0800_0000, "end": 0x0810_0000, "name": "BANK_1", "erasable": true},
        {"start": 0x0810_0000, "end": 0x0820_0000, "name": "BANK_2", "erasable": true},
        {"start": 0x1000_1000, "end": 0x1000_2000, "erasable": true},
        {"start": 0x1FFF_7800, "end": 0x1FFF_7A10, "name": "OTP", "erasable": false},
    ])
}

/// Session answers whose status reports both steps and the regions, after these
fn answers(first: Vec<(&'static str, Value)>) -> Vec<(&'static str, Value)> {
    let mut answers = first;
    for (method, mut answer) in session_answers() {
        let status = match method {
            "session.status" => Some(&mut answer["result"]),
            "session.list" => Some(&mut answer["result"]["sessions"][0]),
            _ => None,
        };
        if let Some(status) = status {
            status["flash_step_ms"] = json!(STEP_MS);
            status["chip_erase_step_ms"] = json!(CHIP_STEP_MS);
            status["erase_all_regions"] = regions();
        }
        answers.push((method, answer));
    }
    answers.push(("flash.program", flash_answer("verified", &[])));
    answers.push(("flash.erase", flash_answer("erased", &[])));
    answers.push(("flash.verify", flash_answer("verified", &[])));
    answers
}

/// Scripted hub, and an ELF to program on it
struct Bench {
    url: String,
    requests: Requests,
    elf: String,
    _dir: tempfile::TempDir,
}

impl Bench {
    async fn new() -> Self {
        Self::first(vec![]).await
    }

    /// Hub that gives these answers before the usual ones
    async fn first(first: Vec<(&'static str, Value)>) -> Self {
        Self::on(recording_hub(true, answers(first)).await)
    }

    fn on((url, requests): (String, Requests)) -> Self {
        let dir = temp_dir();
        let elf = elf_with(dir.path(), "app.elf", &["main"]);
        Self {
            url,
            requests,
            elf,
            _dir: dir,
        }
    }

    fn words<'a>(&'a self, verb: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
        let mut words = vec!["--hub", self.url.as_str(), "--json", "flash", verb];
        if verb != "erase" {
            words.push(&self.elf);
        }
        words.extend_from_slice(extra);
        words
    }

    fn run(&self, verb: &str, extra: &[&str]) -> Output {
        opi(&self.words(verb, extra), &[])
    }

    fn count(&self, method: &str) -> usize {
        params_of(&self.requests, method).len()
    }

    fn assert_untouched(&self, what: &str) {
        for method in ["session.acquire_control", "flash.program", "flash.erase"] {
            assert_eq!(self.count(method), 0, "{what}: {method}");
        }
    }
}

/// The one request a run that succeeds sends
async fn sent(verb: &str, extra: &[&str]) -> Value {
    let bench = Bench::new().await;
    let output = bench.run(verb, extra);
    assert_eq!(code(&output), Some(0), "{extra:?}: {output:?}");
    let mut requests = params_of(&bench.requests, &format!("flash.{verb}"));
    assert_eq!(requests.len(), 1, "{extra:?}: {requests:?}");
    requests.remove(0)
}

fn assert_left_out(params: &Value, names: &[&str]) {
    for name in names {
        assert!(params.get(name).is_none(), "{name}: {params}");
    }
}

/// All a run printed, digits of addresses in one case and without separators
fn printed(output: &Output) -> String {
    format!("{}{}", stdout(output), stderr(output))
}

fn digits(text: &str) -> String {
    text.to_lowercase().replace('_', "")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_program_option_is_sent_with_its_flag_and_left_out_without_it() {
    let all = [
        "preverify",
        "disable_double_buffering",
        "skip_sections",
        "reset",
        "chip_erase",
        "erase_token",
    ];
    assert_left_out(&sent("program", &[]).await, &all);
    let cases: [(&[&str], &str, Value); 5] = [
        (&["--preverify"], "preverify", json!(true)),
        (
            &["--disable-double-buffering"],
            "disable_double_buffering",
            json!(true),
        ),
        (
            &["--skip-section", ".ext"],
            "skip_sections",
            json!([".ext"]),
        ),
        (
            &["--skip-section", ".ext", "--skip-section", ".pad"],
            "skip_sections",
            json!([".ext", ".pad"]),
        ),
        (&["--halt"], "reset", json!("halt")),
    ];
    for (flags, name, value) in cases {
        let params = sent("program", flags).await;
        assert_eq!(params[name], value, "{flags:?}: {params}");
        let others: Vec<&str> = all.into_iter().filter(|other| *other != name).collect();
        assert_left_out(&params, &others);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verify_sends_each_section_to_skip_and_none_without_the_flag() {
    assert_left_out(&sent("verify", &[]).await, &["skip_sections"]);
    let flags = ["--skip-section", ".ext", "--skip-section", ".pad"];
    let params = sent("verify", &flags).await;
    assert_eq!(params["skip_sections"], json!([".ext", ".pad"]), "{params}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn options_that_exclude_each_other_exit_2_and_send_nothing() {
    let cases: [(&str, &[&str], [&str; 2]); 5] = [
        (
            "program",
            &["--chip-erase", "--restore-unwritten"],
            ["--chip-erase", "--restore-unwritten"],
        ),
        (
            "program",
            &["--chip-erase", "--preverify"],
            ["--chip-erase", "--preverify"],
        ),
        (
            "erase",
            &["--all", "--start", "0x0", "--end", "0x800"],
            ["--all", "--start"],
        ),
        ("erase", &["--start", "0x0"], ["--end", "--"]),
        ("erase", &["--end", "0x800"], ["--start", "--"]),
    ];
    for (verb, flags, named) in cases {
        let bench = Bench::new().await;
        // Yes given, so only the refusal can stop it
        let output = bench.run(verb, &[flags, &["--yes"]].concat());
        let text = printed(&output);
        assert_eq!(code(&output), Some(2), "{flags:?}: {text}");
        assert!(!text.contains("unexpected argument"), "{flags:?}: {text}");
        for name in named {
            assert!(text.contains(name), "{flags:?}: {text}");
        }
        bench.assert_untouched(&format!("{flags:?}"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whole_erase_asks_naming_every_region_and_sends_nothing_unanswered() {
    for (verb, flag) in [("erase", "--all"), ("program", "--chip-erase")] {
        let bench = Bench::new().await;
        // Test stdin is no terminal
        let output = bench.run(verb, &[flag]);
        assert_eq!(code(&output), Some(2), "{flag}: {output:?}");
        let refused = document(&output);
        assert_eq!(refused["error"]["name"], "confirmation_needed", "{refused}");
        let text = printed(&output);
        for part in ["BANK_1", "BANK_2", "OTP", TARGET, SETTINGS] {
            assert!(text.contains(part), "{flag}: no {part:?} in {text}");
        }
        assert!(digits(&text).contains(UNNAMED), "{flag}: {text}");
        bench.assert_untouched(flag);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whole_erase_says_what_it_can_clear_and_what_it_does_not() {
    let bank = json!({"start": 0x0800_0000, "end": 0x0810_0000, "name": "BANK_1",
        "erasable": true});
    let other = json!({"start": 0x9000_0000_u32, "end": 0x9010_0000_u32, "name": "EXT",
        "erasable": false});
    let otp = json!({"start": 0x1FFF_7800, "end": 0x1FFF_7A10, "name": "user_otp",
        "erasable": false});
    let all = format!("This erases all flash of {TARGET}: 0x08000000..0x08100000 (BANK_1);");
    let chip = format!("This chip erase of {TARGET} can clear 0x08000000..0x08100000 (BANK_1);");
    let all_unnamed = format!("This asks opi-hub to erase all flash of {TARGET};");
    let chip_unnamed = format!("This chip erase of {TARGET}");
    let kept = "It does not clear 0x1fff7800..0x1fff7a10 (user_otp). ";
    let ext = "clear 0x90000000..0x90100000 (EXT). ";
    let cases = [
        (json!([bank, otp]), &all, &chip, kept.to_owned()),
        (
            json!([bank, other, otp]),
            &all,
            &chip,
            format!("It can also {ext}{kept}"),
        ),
        (
            json!([other]),
            &all_unnamed,
            &chip_unnamed,
            format!("It can {ext}"),
        ),
    ];
    for (listed, erase_all, chip_erase, rest) in cases {
        let mut answers = answers(vec![]);
        for (method, answer) in &mut answers {
            if *method == "session.status" {
                answer["result"]["erase_all_regions"] = listed.clone();
            }
        }
        let bench = Bench::on(recording_hub(true, answers).await);
        for (verb, flag, first) in [
            ("erase", "--all", erase_all),
            ("program", "--chip-erase", chip_erase),
        ] {
            let refused = document(&bench.run(verb, &[flag]));
            let message = refused["error"]["message"].as_str().unwrap();
            let asked = match first.strip_suffix(';') {
                Some(_) => format!("{first} it cannot be undone. {rest}This can also erase chip"),
                None => format!("{first} cannot be undone. {rest}This can also erase chip"),
            };
            assert!(message.contains(&asked), "{asked}\nnot in\n{message}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whole_erase_sends_the_regions_it_showed_in_its_token() {
    for (verb, flag, name) in [
        ("erase", "--all", "erase_all"),
        ("program", "--chip-erase", "chip_erase"),
    ] {
        let params = sent(verb, &[flag, "--yes"]).await;
        assert_eq!(params[name], true, "{params}");
        let token = &params["erase_token"];
        assert_eq!(token["erase_all"], regions(), "{params}");
        assert_eq!(token["target"], TARGET, "{params}");
        assert_eq!(token["region"], "main", "{params}");
        assert!(token.get("range").is_none(), "{params}");
        assert_left_out(&params, &["start", "end", "restore_unwritten", "preverify"]);
        if verb == "erase" {
            assert_eq!(params["region"], "main", "{params}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whole_erase_tells_of_the_erase_sequence_and_sends_it_in_its_token() {
    for (verb, flag) in [("erase", "--all"), ("program", "--chip-erase")] {
        for sequence in [true, false] {
            let mut answers = answers(vec![]);
            for (method, answer) in &mut answers {
                if *method == "session.status" {
                    answer["result"]["erase_sequence"] = json!(sequence);
                }
            }
            let bench = Bench::on(recording_hub(true, answers).await);
            let asked = printed(&bench.run(verb, &[flag]));
            for (part, told) in [
                ("it may clear flash not listed", sequence),
                ("It does not clear", !sequence),
            ] {
                assert_eq!(asked.contains(part), told, "{part:?}: {asked}");
            }
            let output = bench.run(verb, &[flag, "--yes"]);
            assert_eq!(code(&output), Some(0), "{flag} {sequence}: {output:?}");
            let requests = params_of(&bench.requests, &format!("flash.{verb}"));
            let told = requests[0]["erase_token"].get("erase_sequence").cloned();
            assert_eq!(
                told,
                sequence.then_some(json!(true)),
                "{flag}: {requests:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_range_erase_asks_naming_the_range_and_sends_it_with_a_token_for_it() {
    let range = ["--start", "0x081E0000", "--end", "0x08200000"];
    let bench = Bench::new().await;
    let output = bench.run("erase", &range);
    assert_eq!(code(&output), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "confirmation_needed");
    let text = digits(&printed(&output));
    for part in ["81e0000", "8200000", "sector"] {
        assert!(text.contains(part), "no {part:?} in {text}");
    }
    bench.assert_untouched("range");

    let params = sent("erase", &[&range[..], &["--yes"]].concat()).await;
    assert_eq!(params["start"], START, "{params}");
    assert_eq!(params["end"], END, "{params}");
    assert_eq!(params["region"], "main", "{params}");
    let token = &params["erase_token"];
    assert_eq!(token["range"], json!({"start": START, "end": END}));
    assert_eq!(token["target"], TARGET, "{params}");
    assert!(token.get("erase_all").is_none(), "{params}");
    assert_left_out(&params, &["erase_all", "restore_unwritten"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_erase_stays_the_main_flash_alone() {
    let bench = Bench::new().await;
    let text = printed(&bench.run("erase", &[]));
    assert!(text.contains(&format!("main flash of {TARGET}")), "{text}");
    assert!(!text.contains("OTP"), "{text}");
    let params = sent("erase", &["--yes"]).await;
    let new = ["start", "end", "restore_unwritten", "erase_all"];
    assert_left_out(&params, &new);
    assert_left_out(&params["erase_token"], &["range", "erase_all"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resend_past_a_failed_target_check_keeps_every_option() {
    let refusal = json!({"error": {"code": -32019, "message": "refused", "data": {
        "code": "user_file_check_failed", "checks": ["regions_overlap"],
        "check": "regions_overlap", "target_state_uncertain": false,
        "action": "confirm", "origin": "hub",
        "detail": format!("target {TARGET} in /scripted/user-file.yaml: regions overlap")}}});
    let cases: [(&str, &[&str]); 4] = [
        (
            "program",
            &[
                "--preverify",
                "--disable-double-buffering",
                "--skip-section",
                ".ext",
                "--halt",
            ],
        ),
        ("program", &["--chip-erase", "--halt"]),
        ("erase", &["--all"]),
        ("erase", &["--start", "0x081E0000", "--end", "0x08200000"]),
    ];
    for (verb, flags) in cases {
        let method = if verb == "erase" {
            "flash.erase"
        } else {
            "flash.program"
        };
        let bench = Bench::first(vec![(method, refusal.clone())]).await;
        let output = bench.run(verb, &[flags, &["--yes"]].concat());
        assert_eq!(code(&output), Some(0), "{flags:?}: {output:?}");
        let requests = params_of(&bench.requests, method);
        let [first, mut second] = <[Value; 2]>::try_from(requests).unwrap();
        let accepted = second
            .as_object_mut()
            .unwrap()
            .remove("accept_failed_checks");
        assert!(accepted.is_some(), "{flags:?}: {second}");
        assert_eq!(second, first, "{flags:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compare_pass_is_shown_as_a_stage() {
    let compare = notification(
        "flash.progress",
        &json!({"event_seq": 3, "session_id": common::hub::STUB_SESSION,
            "operation_id": OPERATION_ID, "stage": "compare",
            "bytes_done": 512, "total_bytes": 1024}),
    );
    // opi shows the progress of its own flash only, known by this event
    let connection = control_granted()["connection_id"].as_u64().unwrap();
    let issued = flash_operation("flash.program", "issued", connection, json!({}));
    let events = [issued, compare];
    let answer = late(&events, Duration::ZERO, &flash_answer("verified", &[]));
    let bench = Bench::first(vec![("flash.program", answer)]).await;
    let mut words = bench.words("program", &["--preverify"]);
    words.retain(|word| *word != "--json");
    let output = opi(&words, &[]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let shown = stderr(&output);
    let stage = shown.lines().find(|line| line.contains("compare "));
    let stage = stage.unwrap_or_else(|| panic!("no compare stage: {shown}"));
    assert!(stage.starts_with("flash.progress "), "{stage}");
}

/// Accepting negotiate whose flash calls end one status step after silence
fn step_timed_negotiate() -> Value {
    let mut negotiate = accepted();
    for budget in negotiate["budgets"]["methods"].as_array_mut().unwrap() {
        if let Some(flash) = budget.get_mut("flash") {
            flash["added_ms"] = json!(0);
        }
    }
    negotiate
}

/// Answer past the flash step and its margin, inside the chip erase step
const SILENT_ERASE: Duration = Duration::from_secs(14);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_whole_erase_is_waited_for_by_its_own_step() {
    let run = async |verb: &'static str, flags: &'static [&'static str]| {
        let (method, outcome) = if verb == "erase" {
            ("flash.erase", "erased")
        } else {
            ("flash.program", "verified")
        };
        let answer = late(&[], SILENT_ERASE, &flash_answer(outcome, &[]));
        let negotiate = json!({"result": step_timed_negotiate()});
        let first = vec![("hub.negotiate", negotiate), (method, answer)];
        let bench = Bench::first(first).await;
        tokio::task::spawn_blocking(move || code(&bench.run(verb, flags)))
            .await
            .unwrap()
    };
    let (all, chip, main) = tokio::join!(
        run("erase", &["--all", "--yes"]),
        run("program", &["--chip-erase", "--yes"]),
        run("erase", &["--yes"]),
    );
    assert_eq!(all, Some(0), "--all");
    assert_eq!(chip, Some(0), "--chip-erase");
    assert_eq!(main, Some(9), "a main erase keeps the ordinary step");
}

/// Wait after a Ctrl-C on a session with this step
fn cut_bound(step_ms: u64) -> Duration {
    let step = Duration::from_millis(step_ms);
    HubBounds::FROZEN.flash_call_bound(Some(step)).limit
}

/// Ctrl-C to a flash whose own end comes this long after, None for no end:
/// its exit and the time from the signal
async fn cut(verb: &str, flags: &[&str], end: Option<Duration>) -> (Option<i32>, Duration) {
    let (method, outcome) = if verb == "erase" {
        ("flash.erase", "erased")
    } else {
        ("flash.program", "verified")
    };
    let mut later = vec![upon(FLASH_CLOSED)];
    if let Some(after) = end {
        let connection = control_granted()["connection_id"].as_u64().unwrap();
        let summary = json!({"summary": {"outcome": outcome}});
        later.push(common::hub::pause(after));
        later.push(flash_operation(method, "result", connection, summary));
    }
    let first = vec![
        ("session.subscribe", watched(&later)),
        (method, unanswered()),
    ];
    let bench = Bench::on(pinging_hub(answers(first)).await);
    let (mut command, _data) = opi_command(&bench.words(verb, flags));
    own_process_group(&mut command);
    let mut child = command.spawn().unwrap();
    requested(&bench.requests, method, 1).await;
    let signalled = Instant::now();
    common::interrupt(&child);
    let bound = cut_bound(CHIP_STEP_MS) + SIGNAL_MARGIN;
    let exit = ended_within(&mut child, bound, "opi-cli").await;
    assert_eq!(bench.count("session.release_control"), 0, "{flags:?}");
    (exit, signalled.elapsed())
}

/// Each case waits past the ordinary bound, so they run side by side
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_in_a_whole_erase_waits_for_its_end_by_the_chip_erase_step() {
    let ordinary = cut_bound(STEP_MS);
    let after = Some(ordinary + Duration::from_millis((CHIP_STEP_MS - STEP_MS) / 2));
    let (all, chip, main) = tokio::join!(
        cut("erase", &["--all", "--yes"], after),
        cut("program", &["--chip-erase", "--yes"], after),
        cut("erase", &["--yes"], None),
    );
    assert_eq!(all.0, Some(0), "--all ended after {:?}", all.1);
    assert_eq!(chip.0, Some(0), "--chip-erase ended after {:?}", chip.1);
    assert_eq!(main.0, Some(9), "a main erase");
    assert!(main.1 >= ordinary, "{:?}", main.1);
    let chip_bound = cut_bound(CHIP_STEP_MS);
    assert!(main.1 < chip_bound, "a main erase waited {:?}", main.1);
}
