//! Bounded wait for killed test processes

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::install::{is_gone, wait_gone};
use sysinfo::ProcessStatus;

/// Process id no check here treats as a real process
const PID: u32 = 4242;
/// Margin past the bound before a wait counts as hung
const HANG_MARGIN: Duration = Duration::from_secs(2);
/// Look at which the later-look check first says gone
const GONE_ON_LOOK: u32 = 3;

/// Run the wait on a thread, none if it outlives the timeout
fn wait_within(
    pids: Vec<u32>,
    bound: Duration,
    gone: impl FnMut(u32) -> bool + Send + 'static,
    timeout: Duration,
) -> Option<Vec<u32>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(wait_gone(&pids, bound, gone));
    });
    receiver.recv_timeout(timeout).ok()
}

#[test]
fn a_pid_never_gone_is_reported_once_the_bound_passes() {
    let bound = Duration::from_millis(200);
    let left = wait_within(vec![PID], bound, |_| false, bound + HANG_MARGIN);
    assert_eq!(left, Some(vec![PID]));
}

#[test]
fn a_pid_gone_only_on_a_later_look_is_waited_for() {
    let mut looks = 0;
    let gone = move |_: u32| {
        looks += 1;
        looks >= GONE_ON_LOOK
    };
    let left = wait_within(vec![PID], Duration::from_secs(10), gone, HANG_MARGIN);
    assert_eq!(left, Some(vec![]));
}

#[test]
fn pids_gone_at_once_return_at_once() {
    let left = wait_within(
        vec![PID, PID + 1],
        Duration::from_secs(10),
        |_| true,
        Duration::from_secs(1),
    );
    assert_eq!(left, Some(vec![]));
}

#[test]
fn a_zombie_or_unlisted_process_counts_as_gone() {
    assert!(is_gone(Some(ProcessStatus::Zombie)));
    assert!(is_gone(None));
    assert!(!is_gone(Some(ProcessStatus::Run)));
    assert!(!is_gone(Some(ProcessStatus::Sleep)));
}

#[cfg(unix)]
#[test]
fn a_killed_child_is_seen_gone_and_a_live_one_not() {
    use std::process::{Command, Stdio};

    let mut child = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("sleep starts");
    let pid = child.id();
    let mut system = sysinfo::System::new();
    assert!(!common::install::gone_now(&mut system, pid));
    // No wait, so the child stays an unreaped zombie
    child.kill().expect("kill reaches the child");
    let left = wait_gone(&[pid], HANG_MARGIN, |pid| {
        common::install::gone_now(&mut system, pid)
    });
    let _ = child.wait();
    assert!(
        left.is_empty(),
        "killed child {pid} still seen after {HANG_MARGIN:?}"
    );
}
