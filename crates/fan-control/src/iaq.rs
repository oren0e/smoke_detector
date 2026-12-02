/// BSEC's air-quality bands for static IAQ, ordered from best to worst.
///
/// Deriving `Ord` orders the variants by declaration order, so
/// `level >= IaqLevel::HeavilyPolluted` means "Heavily polluted or worse".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IaqLevel {
    Excellent,
    Good,
    LightlyPolluted,
    ModeratelyPolluted,
    HeavilyPolluted,
    SeverelyPolluted,
    ExtremelyPolluted,
}

impl IaqLevel {
    /// Every level, indexed by its discriminant (`level as u8`).
    pub(crate) const ALL: [Self; 7] = [
        Self::Excellent,
        Self::Good,
        Self::LightlyPolluted,
        Self::ModeratelyPolluted,
        Self::HeavilyPolluted,
        Self::SeverelyPolluted,
        Self::ExtremelyPolluted,
    ];

    /// Not public: a NaN would fall through every comparison and come out
    /// as `ExtremelyPolluted`. [`AirReading::from_bsec`] filters non-finite
    /// values first, so it is the only way in.
    fn from_static_iaq(static_iaq: f32) -> Self {
        match static_iaq {
            v if v <= 50.0 => Self::Excellent,
            v if v <= 100.0 => Self::Good,
            v if v <= 150.0 => Self::LightlyPolluted,
            v if v <= 200.0 => Self::ModeratelyPolluted,
            v if v <= 250.0 => Self::HeavilyPolluted,
            v if v <= 350.0 => Self::SeverelyPolluted,
            _ => Self::ExtremelyPolluted,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Excellent => "Excellent",
            Self::Good => "Good",
            Self::LightlyPolluted => "Lightly polluted",
            Self::ModeratelyPolluted => "Moderately polluted",
            Self::HeavilyPolluted => "Heavily polluted",
            Self::SeverelyPolluted => "Severely polluted",
            Self::ExtremelyPolluted => "Extremely polluted",
        }
    }
}

/// A static IAQ value that BSEC trusts, with its band. The fields are
/// private, so the value is always finite and the band always matches it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalibratedIaq {
    static_iaq: f32,
    level: IaqLevel,
}

impl CalibratedIaq {
    pub fn static_iaq(self) -> f32 {
        self.static_iaq
    }

    pub fn level(self) -> IaqLevel {
        self.level
    }
}

/// What one BSEC step says about the air. A stabilizing reading has no
/// value, so nothing downstream can mistake it for a real one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AirReading {
    Stabilizing,
    Calibrated(CalibratedIaq),
}

impl AirReading {
    /// `accuracy` is BSEC's 0-3 accuracy for the static IAQ output. 0 means
    /// stabilization or run-in is still going on.
    pub fn from_bsec(static_iaq: f32, accuracy: u8) -> Self {
        if accuracy == 0 || !static_iaq.is_finite() {
            Self::Stabilizing
        } else {
            Self::Calibrated(CalibratedIaq {
                static_iaq,
                level: IaqLevel::from_static_iaq(static_iaq),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level_of(static_iaq: f32, accuracy: u8) -> Option<IaqLevel> {
        match AirReading::from_bsec(static_iaq, accuracy) {
            AirReading::Stabilizing => None,
            AirReading::Calibrated(iaq) => Some(iaq.level()),
        }
    }

    #[test]
    fn iaq_level_boundaries_match_bosch_bands() {
        let cases = [
            (0.0, IaqLevel::Excellent),
            (50.0, IaqLevel::Excellent),
            (50.1, IaqLevel::Good),
            (100.0, IaqLevel::Good),
            (100.1, IaqLevel::LightlyPolluted),
            (150.0, IaqLevel::LightlyPolluted),
            (150.1, IaqLevel::ModeratelyPolluted),
            (200.0, IaqLevel::ModeratelyPolluted),
            (200.1, IaqLevel::HeavilyPolluted),
            (250.0, IaqLevel::HeavilyPolluted),
            (250.1, IaqLevel::SeverelyPolluted),
            (350.0, IaqLevel::SeverelyPolluted),
            (350.1, IaqLevel::ExtremelyPolluted),
            (500.0, IaqLevel::ExtremelyPolluted),
        ];
        for (static_iaq, expected) in cases {
            assert_eq!(level_of(static_iaq, 3), Some(expected), "static IAQ {static_iaq}");
        }
    }

    #[test]
    fn iaq_level_orders_from_best_to_worst() {
        assert!(IaqLevel::SeverelyPolluted > IaqLevel::HeavilyPolluted);
        assert!(IaqLevel::Excellent < IaqLevel::Good);
    }

    #[test]
    fn air_reading_is_stabilizing_when_accuracy_is_zero() {
        assert_eq!(AirReading::from_bsec(300.0, 0), AirReading::Stabilizing);
    }

    #[test]
    fn air_reading_is_stabilizing_when_iaq_is_not_finite() {
        assert_eq!(AirReading::from_bsec(f32::NAN, 3), AirReading::Stabilizing);
        assert_eq!(AirReading::from_bsec(f32::INFINITY, 3), AirReading::Stabilizing);
    }

    #[test]
    fn air_reading_is_calibrated_at_low_accuracy() {
        assert_eq!(level_of(75.0, 1), Some(IaqLevel::Good));
    }

    #[test]
    fn air_reading_keeps_the_static_iaq_value() {
        let AirReading::Calibrated(iaq) = AirReading::from_bsec(212.5, 2) else {
            panic!("accuracy 2 with a finite value must be calibrated");
        };
        assert_eq!(iaq.static_iaq(), 212.5);
    }
}
