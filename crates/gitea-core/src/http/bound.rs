//! A bound on how long each request may take, for a loop that must end on time.
//!
//! The transport sets no whole-request timeout by default (a release-asset download or a large
//! clone can legitimately take minutes), so a server that accepts a connection and never answers
//! would hang a caller forever. A loop with a deadline of its own (`gea notification watch`)
//! holds a [`Bounded`] guard while it runs: every request this thread prepares meanwhile carries
//! a timeout ([`HttpRequest::timeout`](super::transport::HttpRequest)) of at most `each`, and
//! never reaching past `until`.
//!
//! The retry layer keeps to it too ([`may_retry`]): no retry waits past `until`, and a request
//! that timed out is not repeated, so one request takes at most `each` however the retry policy
//! is set.
//!
//! Per thread, as [`crate::error::render::spell_host_as`] is: a command runs on one thread, and
//! the generated operations build their requests where no caller can reach them, so the bound
//! is held for the time it applies rather than passed to every call.

use std::cell::Cell;
use std::marker::PhantomData;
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
    /// Not `Send`: the bound lives in this thread's slot, so a guard moved to another thread
    /// (a spawned task on a multi-threaded runtime) would restore that thread's slot instead,
    /// leaving this one bound for good and the other's overwritten.
    _this_thread: PhantomData<*const ()>,
}

/// Bound each request this thread prepares to `each`, and to end by `until` when given.
pub fn bound_requests(each: Duration, until: Option<Instant>) -> Bounded {
    let previous = BOUND.with(|b| b.replace(Some(Bound { each, until })));
    Bounded { previous, _this_thread: PhantomData }
}

impl Drop for Bounded {
    fn drop(&mut self) {
        BOUND.with(|b| b.set(self.previous));
    }
}

/// Whether a retry that first waits `after` may be made under the bound held, if any: not when
/// the wait would end past `until`, and not at all for a request that `timed_out`, whose bound
/// is spent. Without a bound, the retry policy alone decides.
pub(crate) fn may_retry(after: Duration, timed_out: bool) -> bool {
    match BOUND.with(Cell::get) {
        None => true,
        Some(_) if timed_out => false,
        Some(Bound { until: Some(until), .. }) => {
            Instant::now().checked_add(after).is_some_and(|end| end <= until)
        }
        Some(Bound { until: None, .. }) => true,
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
    async fn under_a_bound_no_retry_waits_past_until_or_repeats_a_timeout() {
        assert!(may_retry(S(120), false), "no bound: the retry policy decides");
        assert!(may_retry(S(1), true));
        let _bound = bound_requests(S(30), Some(Instant::now() + S(10)));
        assert!(may_retry(S(9), false));
        assert!(!may_retry(S(11), false), "the wait would end past until");
        assert!(!may_retry(Duration::ZERO, true), "a timed-out request used its bound");
        let _no_end = bound_requests(S(30), None);
        assert!(may_retry(S(120), false));
        assert!(!may_retry(Duration::ZERO, true));
    }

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
