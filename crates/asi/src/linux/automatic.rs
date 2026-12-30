// SPDX-License-Identifier: GPL-3.0-or-later
//! The automatic series: a port that started the title only for a benchmark
//! asks for it before the title starts and reads how it ended. The port owns
//! the start and the exit. As on Windows the title opens a new game (see
//! [`super::boot`]) and its start-up scripts are ended (see
//! [`crate::startup`]).

use std::sync::atomic::{AtomicU32, Ordering};

use super::boot::{TitleCode, direct_boot};
use crate::image::Process;

/// Where the automatic series of this session stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Automatic {
    /// Not asked for.
    Off,
    /// Asked for: it waits for the world or flies.
    Running,
    /// Over, with VIrage's exit code (`docs/failures.md`): 0 every measured
    /// run valid, 21 a run invalid or cancelled, 22 not started.
    Ended(u32),
}

// Above every exit code.
const OFF: u32 = u32::MAX;
const ASKED: u32 = u32::MAX - 1;
const RUNNING: u32 = u32::MAX - 2;

/// One automatic series per session.
pub(super) struct Request(AtomicU32);

impl Request {
    const fn new() -> Self {
        Self(AtomicU32::new(OFF))
    }

    fn ask(&self) -> bool {
        self.0.compare_exchange(OFF, ASKED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// The worker takes the request, once.
    pub(super) fn take(&self) -> bool {
        self.0.compare_exchange(ASKED, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    pub(super) fn end(&self, code: u32) {
        self.0.store(code, Ordering::Release);
    }

    fn state(&self) -> Automatic {
        match self.0.load(Ordering::Acquire) {
            OFF => Automatic::Off,
            ASKED | RUNNING => Automatic::Running,
            code => Automatic::Ended(code),
        }
    }
}

pub(super) static REQUEST: Request = Request::new();

/// Asks for the automatic series, once per session and only after
/// [`Session::prepare`](super::session::Session::prepare) and before the
/// title at `base` starts: the title is changed to open a new game in the
/// world, without a save. After an error the title is unchanged and the port
/// must not start it for a benchmark.
pub fn request_automatic(base: usize, code: &dyn TitleCode) -> Result<(), String> {
    let again = "this session already had its automatic benchmark";
    if REQUEST.state() != Automatic::Off {
        return Err(again.into());
    }
    direct_boot(&Process, base, code)?;
    if REQUEST.ask() { Ok(()) } else { Err(again.into()) }
}

/// How the automatic series stands now.
pub fn automatic() -> Automatic {
    REQUEST.state()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_has_one_automatic_series_and_tells_how_it_ended() {
        let r = Request::new();
        assert!(!r.take(), "nothing asked for");
        assert_eq!(r.state(), Automatic::Off);
        assert!(r.ask());
        assert_eq!(r.state(), Automatic::Running, "asked for counts as running");
        assert!(!r.ask(), "a second request while it waits");
        assert!(r.take());
        assert!(!r.take(), "taken once");
        assert_eq!(r.state(), Automatic::Running);
        r.end(21);
        assert_eq!(r.state(), Automatic::Ended(21));
        assert!(!r.ask() && !r.take(), "over for this session");
    }
}
