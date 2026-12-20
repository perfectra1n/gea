//! A bound on how long each request may take, for a loop that must end on time.
//!
//! The transport sets no whole-request timeout by default (a release-asset download or a large
//! clone can legitimately take minutes), so a server that accepts a connection and never answers
//! would hang a caller forever. A loop with a deadline of its own (`gea notification watch`)
//! holds a [`Bounded`] guard while it runs: every request this thread prepares meanwhile carries
//! a timeout ([`HttpRequest::timeout`](super::transport::HttpRequest)) of at most `each`, and
//! never reaching past `until`.
//!
//! Per thread, as [`crate::error::render::spell_host_as`] is: a command runs on one thread, and
//! the generated operations build their requests where no caller can reach them, so the bound
//! is held for the time it applies rather than passed to every call.

use std::cell::Cell;
use std::time::Duration;

use tokio::time::Instant;

/// One bound: each request at most `each`, and none past `until`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bound {
    each: Duration,
    until: Option<Instant>,
}

thread_local! {
    static BOUND: Cell<Option<Bound>> = const { Cell::new(None) };
}

/// Bounds every request this thread prepares while it lives (see the module docs); dropping it
/// restores whatever bound was held before.
#[derive(Debug)]
#[must_use = "the bound lasts only while the guard is held"]
pub struct Bounded {
    previous: Option<Bound>,
}

/// Bound each request this thread prepares to `each`, and to end by `until` when given.
pub fn bound_requests(each: Duration, until: Option<Instant>) -> Bounded {
    let previous = BOUND.with(|b| b.replace(Some(Bound { each, until })));
    Bounded { previous }
}

impl Drop for Bounded {
    fn drop(&mut self) {
        BOUND.with(|b| b.set(self.previous));
    }
}

/// The timeout for a request prepared now: the shorter of the one the request asked for and
/// the bound held, if any. Past `until`, zero: the request fails at once.
pub(crate) fn timeout_for(asked: Option<Duration>) -> Option<Duration> {
    let bound = BOUND.with(Cell::get).map(|b| match b.until {
        Some(until) => b.each.min(until.saturating_duration_since(Instant::now())),
        None => b.each,
    });
    match (asked, bound) {
        (Some(asked), Some(bound)) => Some(asked.min(bound)),
        (asked, bound) => asked.or(bound),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[tokio::test(start_paused = true)]
    async fn a_bound_caps_each_request_and_ends_at_until() {
        assert_eq!(timeout_for(None), None, "no bound, no timeout");
        assert_eq!(timeout_for(Some(S(5))), Some(S(5)));
        {
            let _outer = bound_requests(S(30), Some(Instant::now() + S(40)));
            assert_eq!(timeout_for(None), Some(S(30)));
            assert_eq!(timeout_for(Some(S(5))), Some(S(5)), "a shorter asked timeout wins");
            tokio::time::advance(S(25)).await;
            assert_eq!(timeout_for(None), Some(S(15)), "capped by the time left");
            {
                let _inner = bound_requests(S(2), None);
                assert_eq!(timeout_for(None), Some(S(2)));
            }
            assert_eq!(timeout_for(None), Some(S(15)), "the outer bound is back");
            tokio::time::advance(S(20)).await;
            assert_eq!(timeout_for(None), Some(Duration::ZERO), "past until: at once");
        }
        assert_eq!(timeout_for(None), None, "dropped");
    }
}
