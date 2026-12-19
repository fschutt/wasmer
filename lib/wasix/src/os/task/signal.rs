use std::{sync::Arc, time::Duration};

use wasmer_wasix_types::types::Signal;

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
