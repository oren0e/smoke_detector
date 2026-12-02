use std::fmt::Write as _;
use std::time::Instant;

use crate::{AirReading, CalibratedIaq, IaqLevel, PlugState};

/// One episode of bad air: from the moment the fan turned on until it turned
/// off again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Incident {
    /// Grows by one per incident and survives reboots.
    pub id: u32,
    /// Unix time (UTC seconds) when the fan turned on. `None` when the
    /// ESP32's clock was not set from the network yet.
    pub started_at: Option<u64>,
    /// How long the fan ran, or has run so far for an open incident.
    pub fan_on_secs: u32,
    pub peak_static_iaq: f32,
    pub peak_level: IaqLevel,
}

/// Bump this when the byte layout of [`Incident::encode`] changes, so old
/// records are skipped instead of misread.
const FORMAT_VERSION: u8 = 1;

impl Incident {
    pub const ENCODED_LEN: usize = 24;

    /// Fixed little-endian layout for flash storage:
    /// version, level, 2 reserved bytes, id, started_at (0 = unknown),
    /// fan_on_secs, peak_static_iaq.
    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut bytes = [0u8; Self::ENCODED_LEN];
        bytes[0] = FORMAT_VERSION;
        bytes[1] = self.peak_level as u8;
        bytes[4..8].copy_from_slice(&self.id.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.started_at.unwrap_or(0).to_le_bytes());
        bytes[16..20].copy_from_slice(&self.fan_on_secs.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.peak_static_iaq.to_le_bytes());
        bytes
    }

    /// `None` for bytes that [`Self::encode`] did not produce.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; Self::ENCODED_LEN] = bytes.try_into().ok()?;
        if bytes[0] != FORMAT_VERSION {
            return None;
        }
        let peak_level = *IaqLevel::ALL.get(usize::from(bytes[1]))?;
        let field = |range: std::ops::Range<usize>| &bytes[range];
        let started_at = u64::from_le_bytes(field(8..16).try_into().expect("8-byte range"));
        Some(Self {
            id: u32::from_le_bytes(field(4..8).try_into().expect("4-byte range")),
            started_at: (started_at != 0).then_some(started_at),
            fan_on_secs: u32::from_le_bytes(field(16..20).try_into().expect("4-byte range")),
            peak_static_iaq: f32::from_le_bytes(field(20..24).try_into().expect("4-byte range")),
            peak_level,
        })
    }
}

/// The column order of [`incidents_csv`]. The laptop collector
/// (`tools/collect_incidents.py`) reads these names.
pub const INCIDENTS_CSV_HEADER: &str = "id,started_unix,fan_on_secs,peak_static_iaq,peak_level";

/// Incidents as CSV, one row each, in the given order. An unknown start
/// time is an empty field.
pub fn incidents_csv(incidents: &[Incident]) -> String {
    let mut csv = format!("{INCIDENTS_CSV_HEADER}\n");
    for incident in incidents {
        let started = incident.started_at.map(|unix| unix.to_string()).unwrap_or_default();
        writeln!(
            csv,
            "{},{},{},{:.1},{}",
            incident.id,
            started,
            incident.fan_on_secs,
            incident.peak_static_iaq,
            incident.peak_level.label()
        )
        .expect("writing to a String cannot fail");
    }
    csv
}

#[derive(Debug, Clone, Copy)]
struct OpenIncident {
    id: u32,
    started_at: Option<u64>,
    started: Instant,
    peak: CalibratedIaq,
}

impl OpenIncident {
    fn as_incident(&self, now: Instant) -> Incident {
        Incident {
            id: self.id,
            started_at: self.started_at,
            fan_on_secs: u32::try_from(now.duration_since(self.started).as_secs())
                .unwrap_or(u32::MAX),
            peak_static_iaq: self.peak.static_iaq(),
            peak_level: self.peak.level(),
        }
    }
}

/// Turns the fan policy's decisions into incidents.
#[derive(Debug)]
pub struct IncidentRecorder {
    next_id: u32,
    open: Option<OpenIncident>,
}

impl IncidentRecorder {
    /// `next_id` continues the numbering of the incidents already stored.
    pub fn new(next_id: u32) -> Self {
        Self {
            next_id,
            open: None,
        }
    }

    /// Feed every BSEC step with the policy's desired plug state. Returns
    /// the incident when it ends.
    ///
    /// `wall_clock` is the Unix time in seconds, or `None` while the clock
    /// is not set.
    pub fn on_step(
        &mut self,
        desired: PlugState,
        reading: AirReading,
        now: Instant,
        wall_clock: Option<u64>,
    ) -> Option<Incident> {
        let calibrated = match reading {
            AirReading::Calibrated(iaq) => Some(iaq),
            AirReading::Stabilizing => None,
        };
        match (&mut self.open, desired) {
            (None, PlugState::On) => {
                // The fan only turns on from a calibrated reading, so this
                // waits at most for the step that turned it on.
                if let Some(iaq) = calibrated {
                    self.open = Some(OpenIncident {
                        id: self.next_id,
                        started_at: wall_clock,
                        started: now,
                        peak: iaq,
                    });
                    self.next_id += 1;
                }
                None
            }
            (Some(open), PlugState::On) => {
                if let Some(iaq) = calibrated.filter(|iaq| iaq.static_iaq() > open.peak.static_iaq()) {
                    open.peak = iaq;
                }
                None
            }
            (Some(_), PlugState::Off) => self.open.take().map(|open| open.as_incident(now)),
            (None, PlugState::Off) => None,
        }
    }

    /// The incident in progress, as it stands at `now`.
    pub fn open_incident(&self, now: Instant) -> Option<Incident> {
        self.open.map(|open| open.as_incident(now))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);
    const NOV_27_2026: u64 = 1_795_788_000;

    fn reading(static_iaq: f32) -> AirReading {
        AirReading::from_bsec(static_iaq, 3)
    }

    fn sample_incident(started_at: Option<u64>) -> Incident {
        Incident {
            id: 7,
            started_at,
            fan_on_secs: 754,
            peak_static_iaq: 287.5,
            peak_level: IaqLevel::SeverelyPolluted,
        }
    }

    #[test]
    fn incident_round_trips_through_bytes() {
        for started_at in [Some(NOV_27_2026), None] {
            let incident = sample_incident(started_at);
            assert_eq!(Incident::decode(&incident.encode()), Some(incident));
        }
    }

    #[test]
    fn incident_decode_rejects_wrong_length() {
        let bytes = sample_incident(None).encode();
        assert_eq!(Incident::decode(&bytes[..Incident::ENCODED_LEN - 1]), None);
    }

    #[test]
    fn incident_decode_rejects_unknown_version() {
        let mut bytes = sample_incident(None).encode();
        bytes[0] = FORMAT_VERSION + 1;
        assert_eq!(Incident::decode(&bytes), None);
    }

    #[test]
    fn incident_decode_rejects_unknown_level() {
        let mut bytes = sample_incident(None).encode();
        bytes[1] = 200;
        assert_eq!(Incident::decode(&bytes), None);
    }

    #[test]
    fn incidents_csv_has_header_and_one_row_per_incident() {
        let csv = incidents_csv(&[sample_incident(Some(NOV_27_2026)), sample_incident(None)]);
        assert_eq!(
            csv,
            format!(
                "{INCIDENTS_CSV_HEADER}\n\
                 7,{NOV_27_2026},754,287.5,Severely polluted\n\
                 7,,754,287.5,Severely polluted\n"
            )
        );
    }

    #[test]
    fn recorder_opens_incident_when_fan_turns_on() {
        let mut recorder = IncidentRecorder::new(3);
        let now = Instant::now();
        assert_eq!(recorder.on_step(PlugState::On, reading(230.0), now, Some(NOV_27_2026)), None);
        assert_eq!(
            recorder.open_incident(now + MINUTE),
            Some(Incident {
                id: 3,
                started_at: Some(NOV_27_2026),
                fan_on_secs: 60,
                peak_static_iaq: 230.0,
                peak_level: IaqLevel::HeavilyPolluted,
            })
        );
    }

    #[test]
    fn recorder_closes_incident_with_peak_and_duration_when_fan_turns_off() {
        let mut recorder = IncidentRecorder::new(1);
        let start = Instant::now();
        recorder.on_step(PlugState::On, reading(230.0), start, Some(NOV_27_2026));
        recorder.on_step(PlugState::On, reading(310.0), start + MINUTE, None);
        recorder.on_step(PlugState::On, reading(150.0), start + MINUTE * 2, None);
        let finished = recorder.on_step(PlugState::Off, reading(90.0), start + MINUTE * 12, None);
        assert_eq!(
            finished,
            Some(Incident {
                id: 1,
                started_at: Some(NOV_27_2026),
                fan_on_secs: 720,
                peak_static_iaq: 310.0,
                peak_level: IaqLevel::SeverelyPolluted,
            })
        );
        assert_eq!(recorder.open_incident(start + MINUTE * 12), None);
    }

    #[test]
    fn recorder_numbers_incidents_in_order() {
        let mut recorder = IncidentRecorder::new(5);
        let start = Instant::now();
        let mut ids = Vec::new();
        for episode in 0..2 {
            let on_at = start + MINUTE * 20 * episode;
            recorder.on_step(PlugState::On, reading(230.0), on_at, None);
            let finished = recorder.on_step(PlugState::Off, reading(90.0), on_at + MINUTE * 10, None);
            ids.push(finished.expect("the fan turned off").id);
        }
        assert_eq!(ids, [5, 6]);
    }

    #[test]
    fn recorder_ignores_stabilizing_readings_for_the_peak() {
        let mut recorder = IncidentRecorder::new(1);
        let now = Instant::now();
        recorder.on_step(PlugState::On, reading(230.0), now, None);
        recorder.on_step(PlugState::On, AirReading::Stabilizing, now + MINUTE, None);
        let open = recorder.open_incident(now + MINUTE).expect("the fan is on");
        assert_eq!(open.peak_static_iaq, 230.0);
    }

    #[test]
    fn recorder_opens_no_incident_without_a_calibrated_reading() {
        let mut recorder = IncidentRecorder::new(1);
        let now = Instant::now();
        recorder.on_step(PlugState::On, AirReading::Stabilizing, now, None);
        assert_eq!(recorder.open_incident(now), None);
    }

    #[test]
    fn recorder_records_unknown_start_when_clock_is_not_set() {
        let mut recorder = IncidentRecorder::new(1);
        let now = Instant::now();
        recorder.on_step(PlugState::On, reading(230.0), now, None);
        let open = recorder.open_incident(now).expect("the fan is on");
        assert_eq!(open.started_at, None);
    }
}
