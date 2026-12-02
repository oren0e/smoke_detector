//! When a person smelled smoke, as reported with the button on the status
//! page.
//!
//! The sensor readings alone cannot say whether a dip in gas resistance was
//! smoke or a gust of humid air. These reports are the ground truth that a
//! fan rule is tuned against, by lining them up with the per-minute readings.

use std::collections::VecDeque;
use std::fmt::Write as _;

/// The column the firmware writes and `tools/collect_smells.py` expects.
pub const SMELL_REPORTS_CSV_HEADER: &str = "unix";

/// The reports are compared with per-minute readings, so a second press
/// within the same minute (a double tap, or a browser that resends the form)
/// adds nothing and is dropped.
const MIN_SECS_BETWEEN_REPORTS: u64 = 60;

const ENCODED_REPORT_LEN: usize = 8;

/// Report times in Unix seconds, oldest first, at most `capacity`.
#[derive(Clone, Debug, PartialEq)]
pub struct SmellReports {
    capacity: usize,
    reported_at: VecDeque<u64>,
}

impl SmellReports {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            reported_at: VecDeque::with_capacity(capacity),
        }
    }

    /// Adds a report and drops the oldest one when full. Returns `false`
    /// when the report came too soon after the previous one and was dropped.
    pub fn record(&mut self, unix: u64) -> bool {
        let too_soon = self
            .reported_at
            .back()
            .is_some_and(|&last| unix.abs_diff(last) < MIN_SECS_BETWEEN_REPORTS);
        if too_soon || self.capacity == 0 {
            return false;
        }
        if self.reported_at.len() == self.capacity {
            self.reported_at.pop_front();
        }
        self.reported_at.push_back(unix);
        true
    }

    pub fn len(&self) -> usize {
        self.reported_at.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reported_at.is_empty()
    }

    /// Newest first, for the status page.
    pub fn newest_first(&self) -> impl Iterator<Item = u64> + '_ {
        self.reported_at.iter().rev().copied()
    }

    /// The bytes [`Self::encode`] produces at most, for sizing a read buffer.
    pub fn max_encoded_len(&self) -> usize {
        self.capacity * ENCODED_REPORT_LEN
    }

    /// Little-endian `u64` per report, oldest first, for flash storage.
    pub fn encode(&self) -> Vec<u8> {
        self.reported_at.iter().flat_map(|unix| unix.to_le_bytes()).collect()
    }

    /// `None` for bytes that [`Self::encode`] did not produce. Keeps the
    /// newest `capacity` reports if the stored list is longer.
    pub fn decode(capacity: usize, bytes: &[u8]) -> Option<Self> {
        if bytes.len() % ENCODED_REPORT_LEN != 0 {
            return None;
        }
        let mut reports = Self::new(capacity);
        let stored = bytes.chunks_exact(ENCODED_REPORT_LEN).map(|chunk| {
            u64::from_le_bytes(chunk.try_into().expect("chunks_exact yields 8-byte chunks"))
        });
        let skip = stored.len().saturating_sub(capacity);
        reports.reported_at.extend(stored.skip(skip));
        Some(reports)
    }

    /// One row per report, oldest first.
    pub fn csv(&self) -> String {
        let mut csv = format!("{SMELL_REPORTS_CSV_HEADER}\n");
        for unix in &self.reported_at {
            writeln!(csv, "{unix}").expect("writing to a String cannot fail");
        }
        csv
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEC_1_2026_2120: u64 = 1_796_152_800;

    #[test]
    fn record_keeps_reports_oldest_first() {
        let mut reports = SmellReports::new(4);
        assert!(reports.record(DEC_1_2026_2120));
        assert!(reports.record(DEC_1_2026_2120 + 600));
        assert_eq!(
            reports.newest_first().collect::<Vec<_>>(),
            [DEC_1_2026_2120 + 600, DEC_1_2026_2120]
        );
    }

    #[test]
    fn record_drops_second_press_within_a_minute() {
        let mut reports = SmellReports::new(4);
        assert!(reports.record(DEC_1_2026_2120));
        assert!(!reports.record(DEC_1_2026_2120 + 59));
        assert!(reports.record(DEC_1_2026_2120 + 60));
        assert_eq!(reports.len(), 2);
    }

    #[test]
    fn record_when_full_drops_oldest_report() {
        let mut reports = SmellReports::new(2);
        for minute in 0..3 {
            reports.record(DEC_1_2026_2120 + minute * 60);
        }
        assert_eq!(
            reports.newest_first().collect::<Vec<_>>(),
            [DEC_1_2026_2120 + 120, DEC_1_2026_2120 + 60]
        );
    }

    #[test]
    fn decode_of_encode_returns_same_reports() {
        let mut reports = SmellReports::new(4);
        reports.record(DEC_1_2026_2120);
        reports.record(DEC_1_2026_2120 + 3600);
        assert_eq!(SmellReports::decode(4, &reports.encode()), Some(reports));
    }

    #[test]
    fn decode_of_truncated_bytes_fails() {
        assert_eq!(SmellReports::decode(4, &[0u8; 12]), None);
    }

    #[test]
    fn decode_of_longer_list_keeps_newest_reports() {
        let mut stored = SmellReports::new(3);
        for minute in 0..3 {
            stored.record(DEC_1_2026_2120 + minute * 60);
        }
        let decoded = SmellReports::decode(2, &stored.encode()).expect("valid encoding");
        assert_eq!(
            decoded.newest_first().collect::<Vec<_>>(),
            [DEC_1_2026_2120 + 120, DEC_1_2026_2120 + 60]
        );
    }

    #[test]
    fn csv_lists_reports_oldest_first_under_header() {
        let mut reports = SmellReports::new(4);
        reports.record(DEC_1_2026_2120);
        reports.record(DEC_1_2026_2120 + 600);
        assert_eq!(
            reports.csv(),
            format!("unix\n{DEC_1_2026_2120}\n{}\n", DEC_1_2026_2120 + 600)
        );
    }

    #[test]
    fn csv_of_no_reports_is_header_only() {
        assert_eq!(SmellReports::new(4).csv(), "unix\n");
    }
}
