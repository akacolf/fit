//! Servers that cannot be reached for a moment, as when a computer has just woken up.

use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often to ask at most, if nobody is patient.
const TRIES: u32 = 3;
/// How long to go on trying to reach a server in the middle of something longer.
const PATIENCE: Duration = Duration::from_secs(600);
const LONGEST_PAUSE: Duration = Duration::from_secs(10);

static PATIENT: AtomicBool = AtomicBool::new(false);

/// As long as it lives, a server that cannot be reached is tried for minutes, not seconds.
pub struct Patient(());

pub fn patiently() -> Patient {
    PATIENT.store(true, Ordering::Relaxed);
    Patient(())
}

impl Drop for Patient {
    fn drop(&mut self) {
        PATIENT.store(false, Ordering::Relaxed);
    }
}

/// Whether curl ended before it had a connection: no address for the server or its proxy, or
/// nobody there. Nothing was sent then, so whatever it was can be tried again.
pub fn never_sent(status: ExitStatus) -> bool {
    matches!(status.code(), Some(5..=7))
}

/// The tries of one request.
pub struct Tries {
    start: Instant,
    count: u32,
    pause: Duration,
}

impl Tries {
    /// `pause` is how long to wait after the first. It doubles each time.
    pub fn new(pause: Duration) -> Self {
        Self {
            start: Instant::now(),
            count: 1,
            pause,
        }
    }

    /// Wait, and say whether to try again after trouble that may pass.
    pub fn again(&mut self) -> bool {
        self.count < TRIES && self.wait()
    }

    /// The same if the server was not reached, which may take longer to pass.
    pub fn reach_again(&mut self, host: &str) -> bool {
        if self.count < TRIES {
            return self.wait();
        }
        if !PATIENT.load(Ordering::Relaxed) || self.start.elapsed() + self.pause > PATIENCE {
            return false;
        }
        if self.count == TRIES {
            eprintln!(
                "{host} cannot be reached; trying for up to {} minutes",
                PATIENCE.as_secs() / 60
            );
        }
        self.wait()
    }

    fn wait(&mut self) -> bool {
        std::thread::sleep(self.pause);
        self.pause = (self.pause * 2).min(LONGEST_PAUSE);
        self.count += 1;
        true
    }
}
