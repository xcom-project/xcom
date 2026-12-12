//! Waits for the end of a worker that stop at a limit or when told to, so a
//! worker that does not end cannot hold the end of a run.

use std::time::{Duration, Instant};

/// How long a worker has to end once its stream is closed, before it is
/// killed.
pub const WORKER_END_WAIT: Duration = Duration::from_secs(10);

const POLL: Duration = Duration::from_millis(5);

/// How a bounded wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// The thing waited for happened.
    Done,
    /// The limit passed first.
    TimedOut,
    /// The caller told the wait to stop.
    GaveUp,
}

/// Polls `done` until it holds, `limit` passes or `give_up` holds. A wait
/// that is `Done` at once is `Done` even when `give_up` holds.
pub fn wait_until(
    mut done: impl FnMut() -> bool,
    give_up: &dyn Fn() -> bool,
    limit: Duration,
) -> Wait {
    let until = Instant::now() + limit;
    loop {
        if done() {
            return Wait::Done;
        }
        if give_up() {
            return Wait::GaveUp;
        }
        if Instant::now() >= until {
            return Wait::TimedOut;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_ends_when_the_thing_happens() {
        let mut polls = 0;
        let done = || {
            polls += 1;
            polls == 3
        };
        assert_eq!(
            wait_until(done, &|| false, Duration::from_secs(5)),
            Wait::Done
        );
    }

    #[test]
    fn a_wait_ends_at_its_limit() {
        let wait = wait_until(|| false, &|| false, Duration::from_millis(30));
        assert_eq!(wait, Wait::TimedOut);
    }

    #[test]
    fn a_wait_ends_when_told_to_stop() {
        let wait = wait_until(|| false, &|| true, Duration::from_secs(5));
        assert_eq!(wait, Wait::GaveUp);
    }

    #[test]
    fn what_has_happened_is_done_even_when_told_to_stop() {
        assert_eq!(wait_until(|| true, &|| true, Duration::ZERO), Wait::Done);
    }
}
