//! Who may call `libvpu.so.4`: one decoder at a time in this process, and nobody once the process
//! ends.
//!
//! The library holds a lock that all processes share during a decode. A process that ends in the
//! middle of one never gives it back, and CarPlay stays without a picture until the unit restarts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use super::ffi;
use crate::decoder::DecoderError;

/// How long a new decoder waits for the last one to close: longer than a decode that hangs.
const CLAIM_LIMIT: Duration = Duration::from_secs(2);
/// How often that wait looks at the stop flag.
const STOP_POLL: Duration = Duration::from_millis(20);
/// How long after the start of a call the end of the process still waits for it: longer than a
/// decode that hangs, with its reset. It counts from the start of the call, so that the time an app
/// has already spent on stopping isn't added to it.
const CALL_LIMIT: Duration = Duration::from_millis(1500);

static CHIP: Chip = Chip::new();

/// Takes the chip for one decoder. Ends early when `stop` is set.
pub fn claim(stop: &AtomicBool) -> Result<Claim, DecoderError> {
    extern "C" fn at_exit() {
        CHIP.shut();
    }
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    if !*REGISTERED.get_or_init(|| ffi::at_exit(at_exit)) {
        return Err(DecoderError::Unavailable("can't register an exit handler".into()));
    }
    CHIP.claim(stop, CLAIM_LIMIT)
}

/// The state behind [`claim`]; the process has one, each test its own.
pub struct Chip {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    claimed: bool,
    calling_since: Option<Instant>,
    shut: bool,
}

impl Chip {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(State { claimed: false, calling_since: None, shut: false }),
            changed: Condvar::new(),
        }
    }

    pub fn claim(&'static self, stop: &AtomicBool, limit: Duration) -> Result<Claim, DecoderError> {
        let started = Instant::now();
        let mut state = self.lock();
        while state.claimed {
            if stop.load(Ordering::Acquire) || started.elapsed() >= limit {
                return Err(DecoderError::Unavailable("the last decoder is still open".into()));
            }
            state = self.wait(state, STOP_POLL);
        }
        state.claimed = true;
        Ok(Claim { chip: self, kept: false })
    }

    /// Refuses all further calls and waits for the one that is running, if any. If it is the calling
    /// thread's own, which panicked during it, that only takes the time.
    pub fn shut(&self) {
        let mut state = self.lock();
        state.shut = true;
        while let Some(since) = state.calling_since {
            let left = CALL_LIMIT.saturating_sub(since.elapsed());
            if left.is_zero() {
                return;
            }
            state = self.wait(state, left);
        }
    }

    /// Never panics: [`Chip::shut`] also runs because of a panic.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>, limit: Duration) -> MutexGuard<'a, State> {
        self.changed.wait_timeout(state, limit).unwrap_or_else(PoisonError::into_inner).0
    }
}

impl Default for Chip {
    fn default() -> Self {
        Self::new()
    }
}

/// The right to use the chip, given back when dropped.
pub struct Claim {
    chip: &'static Chip,
    kept: bool,
}

impl Claim {
    /// To be held during all calls of the library. Fails once the process ends.
    pub fn start_call(&self) -> Result<Call, DecoderError> {
        let mut state = self.chip.lock();
        if state.shut {
            return Err(DecoderError::Unavailable("the app is closing".into()));
        }
        state.calling_since = Some(Instant::now());
        Ok(Call { chip: self.chip })
    }

    /// Never gives the chip back, so that nothing in this process opens it again.
    pub fn keep(&mut self) {
        self.kept = true;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.kept {
            self.chip.lock().claimed = false;
            self.chip.changed.notify_all();
        }
    }
}

/// Calls of the library are running; see [`Claim::start_call`].
pub struct Call {
    chip: &'static Chip,
}

impl Drop for Call {
    fn drop(&mut self) {
        self.chip.lock().calling_since = None;
        self.chip.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::thread;

    use super::*;

    static GO_ON: AtomicBool = AtomicBool::new(false);
    static STOP: AtomicBool = AtomicBool::new(true);

    fn chip() -> &'static Chip {
        Box::leak(Box::default())
    }

    #[test]
    fn a_second_claim_waits_for_the_first_but_not_for_long_and_not_after_a_stop() {
        let chip = chip();
        let first = chip.claim(&GO_ON, Duration::ZERO).unwrap();
        assert!(chip.claim(&GO_ON, Duration::from_millis(30)).is_err(), "two at a time");

        let started = Instant::now();
        assert!(chip.claim(&STOP, Duration::from_secs(10)).is_err());
        assert!(started.elapsed() < Duration::from_secs(5), "didn't end early");

        let second = thread::spawn(move || chip.claim(&GO_ON, Duration::from_secs(10)).is_ok());
        thread::sleep(Duration::from_millis(30));
        assert!(!second.is_finished());
        drop(first);
        assert!(second.join().unwrap());
    }

    #[test]
    fn shutting_gives_up_on_a_stuck_call_and_refuses_new_ones() {
        let chip = chip();
        let claim = chip.claim(&GO_ON, Duration::ZERO).unwrap();
        let call = claim.start_call().unwrap();
        // As if most of the limit had passed before the process began to end.
        chip.lock().calling_since = Instant::now().checked_sub(CALL_LIMIT - STOP_POLL);
        let started = Instant::now();
        chip.shut();
        assert!(started.elapsed() < CALL_LIMIT, "waited for the whole limit again");
        drop(call);
        assert!(claim.start_call().is_err());
    }

    /// Needs a process that ends, so the test runs itself in a second one.
    #[test]
    fn the_end_of_the_process_waits_for_a_running_decode() {
        const INNER: &str = "NAC_VIDEO_TEST_EXIT";
        if std::env::var_os(INNER).is_some() {
            let call = claim(&GO_ON).unwrap().start_call().unwrap();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(200));
                let _ = writeln!(io::stderr(), "the decode is over");
                drop(call);
            });
            ffi::exit_for_test(3);
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "vpu::chip::tests::the_end_of_the_process_waits_for_a_running_decode",
            ])
            .arg("--nocapture")
            .env(INNER, "1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(3), "{log}");
        assert!(log.contains("the decode is over"), "{log}");
    }
}
