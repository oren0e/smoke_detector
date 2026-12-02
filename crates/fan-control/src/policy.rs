use std::time::{Duration, Instant};

use crate::{AirReading, IaqLevel};

/// The fan starts at this level or worse.
const TURN_ON_AT: IaqLevel = IaqLevel::HeavilyPolluted;

/// After the minimum on-time, the fan stops at this level or better. The gap
/// to `TURN_ON_AT` is the hysteresis that keeps the relay from flicking when
/// the IAQ hovers near one threshold.
const TURN_OFF_AT: IaqLevel = IaqLevel::Good;

/// The state the Shelly plug should be in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlugState {
    On,
    Off,
}

/// "Fan on" and "when it went on" live in one variant, so a running fan
/// always has a start time and a stopped fan never has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FanState {
    Off,
    On { since: Instant },
}

/// Decides from BSEC readings whether the fan should run.
///
/// Off rule (rule A in docs/plans/01-fan-control-shelly.md): the fan stops
/// only when the minimum on-time has passed *and* the air is back to Good or
/// better. So the fan always runs at least `min_on_time`, and keeps running
/// while the air stays bad.
#[derive(Debug)]
pub struct FanPolicy {
    min_on_time: Duration,
    state: FanState,
}

impl FanPolicy {
    pub fn new(min_on_time: Duration) -> Self {
        Self {
            min_on_time,
            state: FanState::Off,
        }
    }

    /// Feed one reading. Returns the new desired plug state only when it
    /// changes, which is useful for logging. A stabilizing reading never
    /// changes it. [`Self::desired_plug_state`] is the source of truth.
    pub fn on_reading(&mut self, reading: AirReading, now: Instant) -> Option<PlugState> {
        let AirReading::Calibrated(iaq) = reading else {
            return None;
        };
        let level = iaq.level();
        match self.state {
            FanState::Off if level >= TURN_ON_AT => {
                self.state = FanState::On { since: now };
                Some(PlugState::On)
            }
            FanState::On { since }
                if level <= TURN_OFF_AT && now.duration_since(since) >= self.min_on_time =>
            {
                self.state = FanState::Off;
                Some(PlugState::Off)
            }
            FanState::Off | FanState::On { .. } => None,
        }
    }

    /// The state the plug should be in right now.
    pub fn desired_plug_state(&self) -> PlugState {
        match self.state {
            FanState::Off => PlugState::Off,
            FanState::On { .. } => PlugState::On,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN_ON_TIME: Duration = Duration::from_secs(600);
    const STEP: Duration = Duration::from_secs(3);

    /// A calibrated reading in the middle of `level`'s band.
    fn calibrated(level: IaqLevel) -> AirReading {
        let static_iaq = match level {
            IaqLevel::Excellent => 25.0,
            IaqLevel::Good => 75.0,
            IaqLevel::LightlyPolluted => 125.0,
            IaqLevel::ModeratelyPolluted => 175.0,
            IaqLevel::HeavilyPolluted => 225.0,
            IaqLevel::SeverelyPolluted => 300.0,
            IaqLevel::ExtremelyPolluted => 400.0,
        };
        AirReading::from_bsec(static_iaq, 3)
    }

    /// A policy whose fan went on at the returned instant.
    fn running_policy() -> (FanPolicy, Instant) {
        let mut policy = FanPolicy::new(MIN_ON_TIME);
        let started = Instant::now();
        assert_eq!(
            policy.on_reading(calibrated(IaqLevel::HeavilyPolluted), started),
            Some(PlugState::On)
        );
        (policy, started)
    }

    #[test]
    fn fan_policy_starts_off() {
        assert_eq!(FanPolicy::new(MIN_ON_TIME).desired_plug_state(), PlugState::Off);
    }

    #[test]
    fn fan_policy_stays_off_while_air_is_good() {
        let mut policy = FanPolicy::new(MIN_ON_TIME);
        let now = Instant::now();
        for level in [IaqLevel::Excellent, IaqLevel::Good, IaqLevel::LightlyPolluted] {
            assert_eq!(policy.on_reading(calibrated(level), now), None);
        }
        assert_eq!(policy.desired_plug_state(), PlugState::Off);
    }

    #[test]
    fn fan_policy_stays_off_at_moderately_polluted() {
        let mut policy = FanPolicy::new(MIN_ON_TIME);
        let reading = calibrated(IaqLevel::ModeratelyPolluted);
        assert_eq!(policy.on_reading(reading, Instant::now()), None);
    }

    #[test]
    fn fan_policy_turns_on_at_heavily_polluted() {
        let (policy, _) = running_policy();
        assert_eq!(policy.desired_plug_state(), PlugState::On);
    }

    #[test]
    fn fan_policy_turns_on_at_severely_and_extremely_polluted() {
        for level in [IaqLevel::SeverelyPolluted, IaqLevel::ExtremelyPolluted] {
            let mut policy = FanPolicy::new(MIN_ON_TIME);
            assert_eq!(
                policy.on_reading(calibrated(level), Instant::now()),
                Some(PlugState::On),
                "{level:?}"
            );
        }
    }

    #[test]
    fn fan_policy_sends_turn_on_only_once_while_polluted() {
        let (mut policy, started) = running_policy();
        for step in 1..10 {
            let reading = calibrated(IaqLevel::SeverelyPolluted);
            assert_eq!(policy.on_reading(reading, started + STEP * step), None);
        }
    }

    #[test]
    fn fan_policy_ignores_stabilizing_readings_while_off() {
        let mut policy = FanPolicy::new(MIN_ON_TIME);
        assert_eq!(policy.on_reading(AirReading::Stabilizing, Instant::now()), None);
        assert_eq!(policy.desired_plug_state(), PlugState::Off);
    }

    #[test]
    fn fan_policy_ignores_stabilizing_readings_while_on() {
        let (mut policy, started) = running_policy();
        let after_min_on_time = started + MIN_ON_TIME * 2;
        assert_eq!(policy.on_reading(AirReading::Stabilizing, after_min_on_time), None);
        assert_eq!(policy.desired_plug_state(), PlugState::On);
    }

    #[test]
    fn fan_policy_keeps_fan_on_before_min_on_time_even_if_good() {
        let (mut policy, started) = running_policy();
        let just_before = started + MIN_ON_TIME - STEP;
        assert_eq!(policy.on_reading(calibrated(IaqLevel::Excellent), just_before), None);
        assert_eq!(policy.desired_plug_state(), PlugState::On);
    }

    #[test]
    fn fan_policy_turns_off_when_good_after_min_on_time() {
        let (mut policy, started) = running_policy();
        assert_eq!(
            policy.on_reading(calibrated(IaqLevel::Good), started + MIN_ON_TIME),
            Some(PlugState::Off)
        );
        assert_eq!(policy.desired_plug_state(), PlugState::Off);
    }

    #[test]
    fn fan_policy_keeps_fan_on_after_min_on_time_while_still_polluted() {
        let (mut policy, started) = running_policy();
        let later = started + MIN_ON_TIME * 3;
        for level in [IaqLevel::LightlyPolluted, IaqLevel::ModeratelyPolluted] {
            assert_eq!(policy.on_reading(calibrated(level), later), None, "{level:?}");
        }
        assert_eq!(policy.desired_plug_state(), PlugState::On);
    }

    #[test]
    fn fan_policy_turns_on_again_after_turning_off() {
        let (mut policy, started) = running_policy();
        let off_at = started + MIN_ON_TIME;
        policy.on_reading(calibrated(IaqLevel::Good), off_at);
        assert_eq!(
            policy.on_reading(calibrated(IaqLevel::HeavilyPolluted), off_at + STEP),
            Some(PlugState::On)
        );
    }
}
