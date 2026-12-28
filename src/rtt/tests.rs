use std::time::{Duration, Instant};

use clap::Parser;
use opi_client::ClientError;
use opi_protocol::{ErrorAction, ErrorCode, ErrorOrigin, RpcErrorData, RttStopped, RttText};

use super::*;
use crate::exit_codes::Exit;
use crate::output::Failure;

/// Short retry for the write loop rows
const FAST: Retry = Retry {
    wait: Duration::from_millis(10),
    give_up: Duration::from_millis(150),
};

fn reply(epoch: u64, lost: u64, attached: bool) -> RttText {
    RttText {
        text: String::new(),
        next: 0,
        lost,
        epoch,
        stopped: RttStopped::Timeout.into(),
        attached,
        data: None,
        read_halt_seq: None,
    }
}

fn refusal(
    code: ErrorCode,
    reason: &str,
    action: ErrorAction,
    origin: Option<ErrorOrigin>,
) -> ClientError {
    ClientError::Hub {
        code,
        message: format!("refused: {reason}"),
        data: Some(Box::new(RpcErrorData {
            code: Some(reason.to_owned()),
            action: Some(action.into()),
            target_state_uncertain: Some(false),
            origin: origin.map(Into::into),
            ..RpcErrorData::default()
        })),
        raw_data: None,
    }
}

fn not_attached() -> ClientError {
    refusal(
        ErrorCode::InvalidState,
        "rtt_not_attached",
        ErrorAction::FixRequest,
        None,
    )
}

/// Run `send_all` over scripted replies, bytes of each call kept
async fn send(
    data: &[u8],
    replies: Vec<Result<u32, ClientError>>,
    retry: Retry,
) -> (Result<(), InputFailed>, Vec<Vec<u8>>) {
    let mut calls = Vec::new();
    let mut replies = replies.into_iter();
    let result = send_all(
        async |chunk: &[u8]| {
            calls.push(chunk.to_vec());
            replies.next().expect("no more writes expected")
        },
        0,
        data,
        retry,
    )
    .await;
    (result, calls)
}

#[test]
fn a_line_split_across_two_reads_comes_out_once_and_whole() {
    let mut lines = Lines::default();
    assert_eq!(lines.push(0, "tick 0\nti"), vec![(0, "tick 0".to_owned())]);
    assert_eq!(lines.push(9, "ck 1\n"), vec![(7, "tick 1".to_owned())]);
    assert_eq!(lines.flush(), None);
}

#[test]
fn a_line_cursor_at_the_top_of_the_range_stays_there() {
    let mut lines = Lines::default();
    assert_eq!(
        lines.push(u64::MAX, "a\nb\n"),
        vec![(u64::MAX, "a".to_owned()), (u64::MAX, "b".to_owned())]
    );
}

#[tokio::test]
async fn a_start_offset_at_the_top_of_the_range_stays_there() {
    let writer = sink_writer();
    let out = writer.handle();
    let settings = FuzzSettings {
        json_lines: true,
        from: RttFrom::Offset(u64::MAX),
        channel: 0,
    };
    let mut reading = settings.reading(&out);
    let mut held = reply(1, 1, true);
    held.text = "ab".to_owned();
    held.next = 2;
    assert!(reading.show(&held).await);
    assert_eq!(reading.lines.flush(), Some((u64::MAX, "ab".to_owned())));
}

#[test]
fn lines_of_one_read_carry_the_offset_of_their_first_byte() {
    let mut lines = Lines::default();
    let pushed = lines.push(21, "tick 0\ntick 1\ntick 2\n");
    assert_eq!(
        pushed,
        vec![
            (21, "tick 0".to_owned()),
            (28, "tick 1".to_owned()),
            (35, "tick 2".to_owned()),
        ]
    );
    assert_eq!(lines.push(42, ""), Vec::new());
}

#[test]
fn a_partial_line_is_flushed_once_and_the_next_text_starts_fresh() {
    let mut lines = Lines::default();
    assert_eq!(lines.push(0, "tick"), Vec::new());
    assert_eq!(lines.push(4, " 0"), Vec::new());
    assert_eq!(lines.flush(), Some((0, "tick 0".to_owned())));
    assert_eq!(lines.flush(), None);
    // Text after the flush as a new epoch has its own offset
    assert_eq!(lines.push(21, "tick 0\n"), vec![(21, "tick 0".to_owned())]);
}

#[test]
fn a_carriage_return_stays_in_the_line_text() {
    let mut lines = Lines::default();
    assert_eq!(
        lines.push(0, "a\r\nb\n"),
        vec![(0, "a\r".to_owned()), (3, "b".to_owned())]
    );
}

#[test]
fn an_empty_line_is_a_line() {
    let mut lines = Lines::default();
    assert_eq!(
        lines.push(5, "\n\nx\n"),
        vec![(5, String::new()), (6, String::new()), (7, "x".to_owned())]
    );
}

#[test]
fn lost_bytes_give_one_notice_per_reply_that_lost_them() {
    let mut flags = Flags::default();
    assert_eq!(flags.observe(&reply(1, 5, true)), vec![Notice::Lost(5)]);
    assert_eq!(flags.observe(&reply(1, 0, true)), Vec::new());
}

#[test]
fn a_new_epoch_gives_one_notice() {
    let mut flags = Flags::default();
    assert_eq!(flags.observe(&reply(1, 0, true)), Vec::new());
    assert_eq!(flags.observe(&reply(2, 0, true)), vec![Notice::Epoch(2)]);
    assert_eq!(flags.observe(&reply(2, 0, true)), Vec::new());
}

#[test]
fn an_older_epoch_after_a_newer_one_gives_no_notice() {
    let mut flags = Flags::default();
    for epoch in [2, 1, 2] {
        assert_eq!(flags.observe(&reply(epoch, 0, true)), Vec::new());
    }
}

#[test]
fn not_attached_twice_gives_one_waiting_notice() {
    let mut flags = Flags::default();
    assert_eq!(flags.observe(&reply(1, 0, false)), vec![Notice::Waiting]);
    assert_eq!(flags.observe(&reply(1, 0, false)), Vec::new());
}

#[test]
fn not_attached_again_after_attached_gives_a_second_notice() {
    let mut flags = Flags::default();
    assert_eq!(flags.observe(&reply(1, 0, false)), vec![Notice::Waiting]);
    assert_eq!(flags.observe(&reply(1, 0, true)), Vec::new());
    assert_eq!(flags.observe(&reply(1, 0, false)), vec![Notice::Waiting]);
}

#[test]
fn notices_of_one_reply_come_epoch_then_lost_then_waiting() {
    let mut flags = Flags::default();
    assert_eq!(flags.observe(&reply(1, 0, true)), Vec::new());
    assert_eq!(
        flags.observe(&reply(3, 2, false)),
        vec![Notice::Epoch(3), Notice::Lost(2), Notice::Waiting]
    );
}

#[tokio::test]
async fn a_short_write_is_resent_from_the_bytes_written() {
    let data: Vec<u8> = (0..40).collect();
    let (result, calls) = send(&data, vec![Ok(16), Ok(16), Ok(8)], FAST).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        calls,
        vec![data.clone(), data[16..].to_vec(), data[32..].to_vec()]
    );
}

#[tokio::test]
async fn zero_bytes_then_all_taken_resends_once_after_the_retry_wait() {
    let started = Instant::now();
    let (result, calls) = send(b"ping", vec![Ok(0), Ok(4)], FAST).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(calls, vec![b"ping".to_vec(), b"ping".to_vec()]);
    assert!(started.elapsed() >= FAST.wait, "{:?}", started.elapsed());
}

#[tokio::test]
async fn not_attached_then_taken_retries_after_the_retry_wait() {
    let started = Instant::now();
    let (result, calls) = send(b"ping", vec![Err(not_attached()), Ok(4)], FAST).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(calls.len(), 2);
    assert!(started.elapsed() >= FAST.wait, "{:?}", started.elapsed());
}

#[tokio::test]
async fn more_bytes_written_than_sent_counts_as_all_taken() {
    let (result, calls) = send(b"ping", vec![Ok(10)], FAST).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(calls.len(), 1);
}

#[tokio::test]
async fn zero_bytes_past_the_give_up_limit_ends_with_timeout_naming_the_channel() {
    let mut calls = 0;
    let started = Instant::now();
    let result = send_all(
        async |_: &[u8]| {
            calls += 1;
            Ok(0)
        },
        3,
        b"ping",
        FAST,
    )
    .await;
    let failed = result.unwrap_err();
    assert!(!failed.lost, "{failed:?}");
    let failure = failed.failure;
    assert_eq!(failure.exit, Exit::Timeout, "{failure:?}");
    assert_eq!(failure.name(), "timeout");
    assert!(failure.message.contains('3'), "{}", failure.message);
    assert!(failure.message.contains("full"), "{}", failure.message);
    assert!(started.elapsed() >= FAST.give_up, "{:?}", started.elapsed());
    assert!(calls > 1);
}

#[tokio::test]
async fn not_attached_past_the_give_up_limit_ends_with_that_refusal() {
    let replies = (0..1_000).map(|_| Err(not_attached())).collect();
    let (result, _) = send(b"ping", replies, FAST).await;
    let failed = result.unwrap_err();
    assert!(!failed.lost, "{failed:?}");
    let failure = failed.failure;
    assert_eq!(failure.exit, Exit::State, "{failure:?}");
    assert_eq!(failure.code, Some(-32012));
}

#[tokio::test]
async fn the_give_up_limit_counts_from_the_last_byte_taken() {
    // Gaps under the limit, total over it
    let started = Instant::now();
    let gap = FAST.give_up * 2 / 3;
    let mut calls = 0;
    let result = send_all(
        async |data: &[u8]| {
            calls += 1;
            let due = gap * (3 - u32::try_from(data.len()).unwrap());
            Ok(u32::from(started.elapsed() >= due))
        },
        0,
        b"ab",
        FAST,
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(started.elapsed() > FAST.give_up, "{:?}", started.elapsed());
}

#[tokio::test]
async fn another_refusal_ends_the_send_at_once_through_its_exit() {
    let refused = refusal(
        ErrorCode::NoController,
        "no_controller",
        ErrorAction::AcquireControl,
        Some(ErrorOrigin::Hub),
    );
    let (result, calls) = send(b"ping", vec![Err(refused)], FAST).await;
    let failed = result.unwrap_err();
    assert!(!failed.lost, "{failed:?}");
    assert_eq!(failed.failure.exit, Exit::Control);
    assert_eq!(calls.len(), 1);
    let (result, calls) = send(b"ping", vec![Err(ClientError::Closed)], FAST).await;
    let failed = result.unwrap_err();
    assert!(failed.lost, "{failed:?}");
    let failure = failed.failure;
    assert_eq!(failure.exit, Exit::Uncertain, "{failure:?}");
    assert_eq!(failure.name(), "outcome_unknown");
    assert_eq!(calls.len(), 1);
}

#[test]
fn the_reader_connection_lost_is_connection_closed_exit_3() {
    for error in [
        ClientError::Closed,
        ClientError::Transport(std::sync::Arc::new(std::io::Error::other("reset"))),
    ] {
        let failure = Failure::rtt_closed(&error, Duration::from_mins(1));
        assert_eq!(failure.exit, Exit::Hub, "{failure:?}");
        assert_eq!(failure.name(), "connection_closed");
        assert_eq!(failure.code, None);
    }
}

#[test]
fn a_full_down_channel_is_timeout_naming_the_channel() {
    let failure = Failure::rtt_down_full(5);
    assert_eq!(failure.exit, Exit::Timeout);
    assert_eq!(failure.name(), "timeout");
    assert!(failure.message.contains('5'), "{}", failure.message);
}

/// RTT args as clap parses them from the words after `opi rtt`
fn rtt_args(words: &[&str]) -> RttArgs {
    let cli = crate::commands::Cli::try_parse_from(["opi", "rtt"].iter().chain(words)).unwrap();
    match cli.command {
        crate::commands::Command::Rtt(args) => args,
        other => panic!("not rtt: {other:?}"),
    }
}

#[test]
fn the_control_block_comes_from_the_elf_the_address_or_nowhere() {
    const ADDRESS: u32 = 0x2400_0000;
    const GLOBAL_OBJECT: u8 = (1 << 4) | 1;
    let dir = tempfile::tempdir().unwrap();
    let elf = dir.path().join("app.elf");
    let bytes = opi_symbols::test_elf::TestElf::new()
        .symbol("_SEGGER_RTT", ADDRESS, 1024, GLOBAL_OBJECT, 1)
        .bytes();
    std::fs::write(&elf, bytes).unwrap();
    let exact = Some(RttControlBlock::Exact {
        address: u64::from(ADDRESS),
    });

    let elf = elf.to_str().unwrap();
    assert_eq!(control_block(&rtt_args(&["--elf", elf])).unwrap(), exact);
    for address in ["0x24000000", "603979776"] {
        let args = rtt_args(&["--control-block", address]);
        assert_eq!(control_block(&args).unwrap(), exact, "{address}");
    }
    assert_eq!(control_block(&rtt_args(&[])).unwrap(), None);
}

#[test]
fn an_unreadable_elf_is_a_usage_failure_naming_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.elf");
    let missing = missing.to_str().unwrap();
    let failure = control_block(&rtt_args(&["--elf", missing])).unwrap_err();
    assert_eq!(failure.exit, Exit::Usage, "{failure:?}");
    assert_eq!(failure.name(), "unreadable_file");
    assert!(failure.message.contains(missing), "{}", failure.message);
}
