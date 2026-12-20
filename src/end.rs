//! End signal of a long run, Ctrl-C, Ctrl-Break and SIGTERM

use std::future::Future;

use crate::exit_codes::Exit;

/// Ctrl-C, Windows Ctrl-Break and Unix SIGTERM, kept from creation
///
/// Default listens to nothing, so its recv never resolves
#[derive(Debug, Default)]
pub(crate) struct EndSignal {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
}

impl EndSignal {
    /// Handlers registered now, a later signal is kept for recv
    #[cfg(unix)]
    pub(crate) fn new() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        Self {
            interrupt: signal(SignalKind::interrupt()).ok(),
            terminate: signal(SignalKind::terminate()).ok(),
        }
    }

    /// Handlers registered now, a later signal is kept for recv
    #[cfg(windows)]
    pub(crate) fn new() -> Self {
        Self {
            ctrl_c: tokio::signal::windows::ctrl_c().ok(),
            ctrl_break: tokio::signal::windows::ctrl_break().ok(),
        }
    }

    /// Next signal, cancel safe, pending without a handler
    pub(crate) async fn recv(&mut self) {
        #[cfg(unix)]
        let (first, second) = (&mut self.interrupt, &mut self.terminate);
        #[cfg(windows)]
        let (first, second) = (&mut self.ctrl_c, &mut self.ctrl_break);
        // Driver gone counts as a signal
        tokio::select! {
            Some(_) = async { Some(first.as_mut()?.recv().await) } => {}
            Some(_) = async { Some(second.as_mut()?.recv().await) } => {}
            else => std::future::pending().await,
        }
    }

    /// Output of the step, None when a signal comes first
    pub(crate) async fn before<F: Future>(&mut self, step: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            () = self.recv() => None,
            output = step => Some(output),
        }
    }
}

/// Exit 0 at the second signal, end steps after the first may block
pub(crate) async fn exit_on_second(mut signal: EndSignal) {
    signal.recv().await;
    signal.recv().await;
    std::process::exit(i32::from(Exit::Ok.code()));
}
