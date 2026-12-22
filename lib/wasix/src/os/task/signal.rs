use std::{sync::Arc, time::Duration};

use wasmer_wasix_types::{types::Signal, wasi::SigactionFlags};

#[derive(thiserror::Error, Debug)]
#[error("Signal could not be delivered")]
pub struct SignalDeliveryError;

/// Signal handles...well...they process signals
pub trait SignalHandlerAbi
where
    Self: std::fmt::Debug,
{
    /// Processes a signal
    fn signal(&self, signal: u8) -> Result<(), SignalDeliveryError>;
}

pub type DynSignalHandlerAbi = dyn SignalHandlerAbi + Send + Sync + 'static;

/// What the guest's libc reported through `proc_sigaction`: which signals a function
/// handles, and which of those handlers have SA_RESTART. Process-wide; a fork copies
/// it, an exec starts from the default again.
///
/// Until the first report, every signal counts as handled with SA_RESTART (a libc
/// without `proc_sigaction` dispatches every signal itself). From the first report
/// on, a signal that was never reported has no handler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SigactionTable {
    reported: bool,
    handler: u64,
    restart: u64,
}

impl SigactionTable {
    fn bit(sig: Signal) -> u64 {
        1u64 << (sig as u8 as u32 % 64)
    }

    /// Records the disposition the libc reported for `sig`.
    pub fn set(&mut self, sig: Signal, flags: SigactionFlags) {
        let bit = Self::bit(sig);
        self.reported = true;
        self.handler &= !bit;
        self.restart &= !bit;
        if flags.contains(SigactionFlags::HANDLER) {
            self.handler |= bit;
            if flags.contains(SigactionFlags::RESTART) {
                self.restart |= bit;
            }
        }
    }

    /// Whether a function handles `sig`.
    pub fn has_handler(&self, sig: Signal) -> bool {
        !self.reported || self.handler & Self::bit(sig) != 0
    }

    /// Whether the libc said that a function handles `sig`. One that says nothing
    /// may take the default action itself.
    pub fn is_known_to_handle(&self, sig: Signal) -> bool {
        self.reported && self.has_handler(sig)
    }

    /// Whether the handler of `sig` has SA_RESTART.
    pub fn restarts(&self, sig: Signal) -> bool {
        !self.reported || self.restart & Self::bit(sig) != 0
    }
}

/// Which guest handlers ran while signals were processed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HandlerRun {
    /// No handler ran: no signal, only ignored ones, or host-only wake-ups.
    #[default]
    None,
    /// Handlers ran, and every one has SA_RESTART.
    Restarting,
    /// At least one handler without SA_RESTART ran.
    Interrupting,
}

impl HandlerRun {
    /// This run plus one more handler, with or without SA_RESTART.
    pub fn and(self, restarts: bool) -> Self {
        match (self, restarts) {
            (HandlerRun::Interrupting, _) | (_, false) => HandlerRun::Interrupting,
            _ => HandlerRun::Restarting,
        }
    }
}

/// What a blocking call does after a guest signal handler ran (Linux's rules).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterHandler {
    /// It goes on waiting: thread_join, exec, a CPU backoff (and in #28 resolve,
    /// proc_spawn, sock_send_file).
    Restart,
    /// It ends with EINTR, also with SA_RESTART: poll, select, epoll_wait, nanosleep.
    Interrupt,
    /// It ends with EINTR unless every handler that ran has SA_RESTART: waitpid,
    /// read on a pipe, socket or terminal, accept, recv, futex_wait.
    InterruptUnlessRestart,
}

impl AfterHandler {
    /// Whether the call ends with EINTR after `run`.
    pub fn interrupts(self, run: HandlerRun) -> bool {
        match (self, run) {
            (_, HandlerRun::None) | (AfterHandler::Restart, _) => false,
            (AfterHandler::Interrupt, _) => true,
            (AfterHandler::InterruptUnlessRestart, HandlerRun::Interrupting) => true,
            (AfterHandler::InterruptUnlessRestart, HandlerRun::Restarting) => false,
        }
    }
}

/// Whether the POSIX default action of `sig` ends the process (the "T" and "A" rows of
/// signal(7)). SIGCHLD, SIGURG, SIGWINCH and SIGCONT are ignored by default; the stop
/// signals stop instead of ending the process; Sigwakeup is host-side only.
pub fn default_action_terminates(sig: Signal) -> bool {
    matches!(
        sig,
        Signal::Sighup
            | Signal::Sigint
            | Signal::Sigquit
            | Signal::Sigill
            | Signal::Sigtrap
            | Signal::Sigabrt
            | Signal::Sigbus
            | Signal::Sigfpe
            | Signal::Sigkill
            | Signal::Sigusr1
            | Signal::Sigsegv
            | Signal::Sigusr2
            | Signal::Sigpipe
            | Signal::Sigalrm
            | Signal::Sigterm
            | Signal::Sigstkflt
            | Signal::Sigxcpu
            | Signal::Sigxfsz
            | Signal::Sigvtalrm
            | Signal::Sigprof
            | Signal::Sigpoll
            | Signal::Sigpwr
            | Signal::Sigsys
    )
}

/// An interval timer of a process (`proc_raise_interval`, which `setitimer`
/// calls). A host task sleeps for `interval` and raises `signal`.
#[derive(Debug)]
pub struct WasiSignalInterval {
    /// Signal that will be raised
    pub signal: Signal,
    /// Time between the signals
    pub interval: Duration,
    /// Flag that indicates if the signal should repeat
    pub repeat: bool,
    /// Which setting of the timer this is. A task that wakes for a timer
    /// that was set again meanwhile does not raise the signal.
    pub generation: u64,
    /// The host task waits on the other end. Dropping this (the timer is set
    /// again, stopped, or its process ends) ends the task at once.
    pub stop: tokio::sync::oneshot::Sender<()>,
}

/// The shortest interval a timer runs at: a shorter one is raised to it, so
/// that a guest cannot make the host raise signals in a busy loop.
pub const MIN_SIGNAL_INTERVAL: Duration = Duration::from_micros(100);

/// Tick `n` of a timer that started at `start` is due at `start + n *
/// interval`, so the wake latency does not add up. Returns the tick after
/// `fired`, or, if the timer fell behind by more than one period at `now`,
/// the first tick still ahead: missed ticks are skipped, not fired in a
/// burst. Times are in nanoseconds; `interval` is not 0.
pub(crate) fn next_signal_tick(start: u128, interval: u128, fired: u128, now: u128) -> u128 {
    let next = fired + 1;
    if start + next * interval > now {
        return next;
    }
    (now - start) / interval + 1
}

pub fn default_signal_handler() -> Arc<DynSignalHandlerAbi> {
    #[derive(Debug)]
    struct DefaultHandler {}
    impl SignalHandlerAbi for DefaultHandler {
        fn signal(&self, signal: u8) -> Result<(), SignalDeliveryError> {
            if let Ok(signal) = TryInto::<Signal>::try_into(signal) {
                match signal {
                    Signal::Sigkill
                    | Signal::Sigterm
                    | Signal::Sigabrt
                    | Signal::Sigquit
                    | Signal::Sigint
                    | Signal::Sigstop => {
                        tracing::debug!("handling terminate signal");
                        std::process::exit(1);
                    }
                    signal => tracing::info!("unhandled signal - {:?}", signal),
                }
            } else {
                tracing::info!("unknown signal - {}", signal)
            }
            Ok(())
        }
    }
    Arc::new(DefaultHandler {})
}

#[cfg(test)]
mod sigaction_tests {
    use super::*;

    #[test]
    fn a_table_without_reports_handles_and_restarts_every_signal() {
        let table = SigactionTable::default();
        assert!(table.has_handler(Signal::Sigalrm) && table.restarts(Signal::Sigalrm));
    }

    #[test]
    fn after_the_first_report_an_unreported_signal_has_no_handler() {
        let mut table = SigactionTable::default();
        table.set(Signal::Sigint, SigactionFlags::HANDLER);
        assert!(table.has_handler(Signal::Sigint) && !table.restarts(Signal::Sigint));
        assert!(!table.has_handler(Signal::Sigalrm) && !table.restarts(Signal::Sigalrm));
        table.set(
            Signal::Sigalrm,
            SigactionFlags::HANDLER | SigactionFlags::RESTART,
        );
        assert!(table.has_handler(Signal::Sigalrm) && table.restarts(Signal::Sigalrm));
        // SIG_IGN or SIG_DFL again: no handler, no restart.
        table.set(Signal::Sigalrm, SigactionFlags::RESTART);
        assert!(!table.has_handler(Signal::Sigalrm) && !table.restarts(Signal::Sigalrm));
    }

    #[test]
    fn calls_follow_linux_after_a_handler() {
        use AfterHandler::*;
        use HandlerRun::*;
        let restarting = HandlerRun::None.and(true);
        let interrupting = restarting.and(false);
        assert_eq!((restarting, interrupting), (Restarting, Interrupting));
        assert_eq!(interrupting.and(true), Interrupting);
        for after in [Restart, Interrupt, InterruptUnlessRestart] {
            assert!(!after.interrupts(HandlerRun::None));
        }
        assert!(!Restart.interrupts(Interrupting));
        assert!(Interrupt.interrupts(Restarting) && Interrupt.interrupts(Interrupting));
        assert!(!InterruptUnlessRestart.interrupts(Restarting));
        assert!(InterruptUnlessRestart.interrupts(Interrupting));
    }
}
