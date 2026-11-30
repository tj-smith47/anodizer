//! The fixed time limits of the network-bound spawns that have no config key.

use std::time::Duration;

#[cfg(any(test, feature = "test-helpers"))]
thread_local! {
    static OVERRIDE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

/// The limit a spawn bounded by the fixed `limit` runs under: `limit`
/// itself, unless a test on this thread has shortened every fixed limit
/// through `shorten_fixed_limits`, so a test can watch a call that never
/// answers end at its limit without waiting minutes for it.
pub fn fixed_limit(limit: Duration) -> Duration {
    #[cfg(any(test, feature = "test-helpers"))]
    if let Some(short) = OVERRIDE.with(std::cell::Cell::get) {
        return short;
    }
    limit
}

/// Shortens every [`fixed_limit`] read on this thread to `limit` until the
/// returned guard is dropped.
#[cfg(any(test, feature = "test-helpers"))]
pub fn shorten_fixed_limits(limit: Duration) -> FixedLimitOverride {
    let previous = OVERRIDE.with(|o| o.replace(Some(limit)));
    FixedLimitOverride { previous }
}

/// The limit a test on this thread shortened every fixed limit to, if any,
/// so a worker thread the call moves to can shorten its own the same way.
#[cfg(any(test, feature = "test-helpers"))]
pub(crate) fn shortened_fixed_limit() -> Option<Duration> {
    OVERRIDE.with(std::cell::Cell::get)
}

/// Restores the fixed limits of this thread when dropped.
#[cfg(any(test, feature = "test-helpers"))]
#[must_use = "the fixed limits are restored when the guard is dropped"]
pub struct FixedLimitOverride {
    previous: Option<Duration>,
}

#[cfg(any(test, feature = "test-helpers"))]
impl Drop for FixedLimitOverride {
    fn drop(&mut self) {
        OVERRIDE.with(|o| o.set(self.previous));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortened_fixed_limit_holds_until_its_guard_is_dropped() {
        let five_minutes = Duration::from_secs(300);
        assert_eq!(fixed_limit(five_minutes), five_minutes);
        {
            let _short = shorten_fixed_limits(Duration::from_millis(200));
            assert_eq!(fixed_limit(five_minutes), Duration::from_millis(200));
        }
        assert_eq!(fixed_limit(five_minutes), five_minutes);
    }
}
