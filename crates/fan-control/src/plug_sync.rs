use std::time::{Duration, Instant};

use crate::PlugState;

/// The timing rules of [`PlugSync`].
#[derive(Debug, Clone, Copy)]
pub struct PlugTimings {
    /// While the fan should run, send "on" again this often.
    pub reassert_interval: Duration,
    /// After a failed request, wait this long before the next one.
    pub retry_interval: Duration,
    /// A desired "on" that has not been repeated for this long has expired.
    pub desired_on_expiry: Duration,
}

/// Decides when the plug thread must send a desired state to the Shelly plug.
///
/// * The first state after boot always goes out. The desired state starts
///   as "off", so a reboot converges the plug to off.
/// * A changed desired state goes out at once.
/// * While the fan should run, "on" goes out again every
///   `reassert_interval`. The firmware attaches the plug's flip-back timer
///   to every "on", so the plug switches itself off when these stop.
/// * The BSEC loop repeats the desired state every step. If a desired "on"
///   is not repeated within `desired_on_expiry`, the BSEC loop has hung, and
///   the reasserts stop, so the flip-back timer switches the fan off.
/// * An accepted "off" is not repeated, so a fan that someone switched on by
///   hand stays on.
/// * After a failed request, nothing goes out until `retry_interval` has
///   passed, so a missing plug is not hammered.
#[derive(Debug)]
pub struct PlugSync {
    timings: PlugTimings,
    desired: PlugState,
    desired_at: Instant,
    last_accepted: Option<AcceptedState>,
    retry_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct AcceptedState {
    state: PlugState,
    at: Instant,
}

impl PlugSync {
    pub fn new(timings: PlugTimings, now: Instant) -> Self {
        Self {
            timings,
            desired: PlugState::Off,
            desired_at: now,
            last_accepted: None,
            retry_at: None,
        }
    }

    pub fn set_desired(&mut self, state: PlugState, now: Instant) {
        self.desired = state;
        self.desired_at = now;
    }

    /// The state to send now, if any.
    pub fn state_due(&self, now: Instant) -> Option<PlugState> {
        if self.retry_at.is_some_and(|retry_at| now < retry_at) {
            return None;
        }
        let desired_on_expired = self.desired == PlugState::On
            && now.duration_since(self.desired_at) >= self.timings.desired_on_expiry;
        if desired_on_expired {
            return None;
        }
        let due = match self.last_accepted {
            None => true,
            Some(accepted) => {
                accepted.state != self.desired
                    || (accepted.state == PlugState::On
                        && now.duration_since(accepted.at) >= self.timings.reassert_interval)
            }
        };
        due.then_some(self.desired)
    }

    pub fn record_success(&mut self, state: PlugState, now: Instant) {
        self.last_accepted = Some(AcceptedState { state, at: now });
        self.retry_at = None;
    }

    pub fn record_failure(&mut self, now: Instant) {
        self.retry_at = Some(now + self.timings.retry_interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMINGS: PlugTimings = PlugTimings {
        reassert_interval: Duration::from_secs(60),
        retry_interval: Duration::from_secs(10),
        desired_on_expiry: Duration::from_secs(30),
    };
    const SECOND: Duration = Duration::from_secs(1);

    /// A sync whose plug accepted "on" at the returned instant.
    fn running_sync() -> (PlugSync, Instant) {
        let now = Instant::now();
        let mut sync = PlugSync::new(TIMINGS, now);
        sync.set_desired(PlugState::On, now);
        sync.record_success(PlugState::On, now);
        (sync, now)
    }

    #[test]
    fn plug_sync_sends_off_at_boot() {
        let now = Instant::now();
        assert_eq!(PlugSync::new(TIMINGS, now).state_due(now), Some(PlugState::Off));
    }

    #[test]
    fn plug_sync_does_not_repeat_accepted_off() {
        let now = Instant::now();
        let mut sync = PlugSync::new(TIMINGS, now);
        sync.record_success(PlugState::Off, now);
        assert_eq!(sync.state_due(now + TIMINGS.reassert_interval * 10), None);
    }

    #[test]
    fn plug_sync_sends_changed_desired_state_at_once() {
        let now = Instant::now();
        let mut sync = PlugSync::new(TIMINGS, now);
        sync.record_success(PlugState::Off, now);
        sync.set_desired(PlugState::On, now);
        assert_eq!(sync.state_due(now), Some(PlugState::On));
    }

    #[test]
    fn plug_sync_reasserts_on_only_after_reassert_interval() {
        let (mut sync, start) = running_sync();
        let reassert_at = start + TIMINGS.reassert_interval;
        sync.set_desired(PlugState::On, reassert_at - SECOND);
        assert_eq!(sync.state_due(reassert_at - SECOND), None);
        assert_eq!(sync.state_due(reassert_at), Some(PlugState::On));
    }

    #[test]
    fn plug_sync_stops_reasserting_on_when_desired_state_is_not_repeated() {
        let (sync, start) = running_sync();
        assert_eq!(sync.state_due(start + TIMINGS.reassert_interval), None);
    }

    #[test]
    fn plug_sync_waits_retry_interval_after_failure() {
        let now = Instant::now();
        let mut sync = PlugSync::new(TIMINGS, now);
        sync.record_failure(now);
        assert_eq!(sync.state_due(now + TIMINGS.retry_interval - SECOND), None);
        assert_eq!(sync.state_due(now + TIMINGS.retry_interval), Some(PlugState::Off));
    }

    #[test]
    fn plug_sync_waits_retry_interval_even_when_desired_state_changes() {
        let now = Instant::now();
        let mut sync = PlugSync::new(TIMINGS, now);
        sync.record_failure(now);
        sync.set_desired(PlugState::On, now + SECOND);
        assert_eq!(sync.state_due(now + SECOND), None);
        let retry_at = now + TIMINGS.retry_interval;
        sync.set_desired(PlugState::On, retry_at);
        assert_eq!(sync.state_due(retry_at), Some(PlugState::On));
    }
}
