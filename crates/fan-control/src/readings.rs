//! A per-minute log of the sensor values, so the fan rule can be designed
//! from real data instead of guesses.
//!
//! BSEC produces values every 3 s. One row per minute keeps a week in a few
//! hundred KB. Each row has the values at the end of its minute, plus the
//! lowest gas resistance during the minute, because a short puff of smoke
//! can drop the gas resistance and recover within the minute.
//!
//! Rows are keyed by the wall-clock minute. Without a clock (no SNTP yet),
//! nothing is recorded, because a reading without a time cannot be lined up
//! with when the smoking happened.

use std::collections::TryReserveError;
use std::collections::VecDeque;
use std::fmt::Write as _;

/// The values that one BSEC step produced, as the main loop sees them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SensorValues {
    pub static_iaq: f32,
    pub iaq_accuracy: u8,
    pub iaq: f32,
    pub gas_kohm: f32,
    pub temp_c: f32,
    pub rh_pct: f32,
    pub pressure_hpa: f32,
    pub bvoc_ppm: f32,
    pub co2_ppm: f32,
    pub fan_requested: bool,
}

/// One finished minute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MinuteReading {
    /// Unix time of the start of the minute.
    pub minute_unix: u64,
    /// The values from the minute's last BSEC step.
    pub last: SensorValues,
    pub gas_kohm_min: f32,
}

pub const READINGS_CSV_HEADER: &str = "unix,static_iaq,iaq_accuracy,iaq,gas_kohm,gas_kohm_min,\
     temp_c,rh_pct,pressure_hpa,bvoc_ppm,co2_ppm,fan_requested";

impl MinuteReading {
    /// One CSV line, with the trailing newline, in [`READINGS_CSV_HEADER`] order.
    pub fn write_csv_line(&self, csv: &mut String) {
        let values = &self.last;
        writeln!(
            csv,
            "{},{:.1},{},{:.1},{:.1},{:.1},{:.2},{:.1},{:.1},{:.2},{:.0},{}",
            self.minute_unix,
            values.static_iaq,
            values.iaq_accuracy,
            values.iaq,
            values.gas_kohm,
            self.gas_kohm_min,
            values.temp_c,
            values.rh_pct,
            values.pressure_hpa,
            values.bvoc_ppm,
            values.co2_ppm,
            u8::from(values.fan_requested),
        )
        .expect("writing to a String cannot fail");
    }
}

/// The minute that is still collecting steps.
#[derive(Clone, Copy, Debug)]
struct OpenMinute {
    minute_unix: u64,
    last: SensorValues,
    gas_kohm_min: f32,
}

/// The last `capacity` finished minutes, oldest first. The oldest row is
/// dropped when a new one does not fit.
#[derive(Debug)]
pub struct ReadingLog {
    capacity: usize,
    rows: VecDeque<MinuteReading>,
    open: Option<OpenMinute>,
}

impl ReadingLog {
    /// Reserve room for all `capacity` rows now, so that the log never
    /// allocates later. Fails instead of aborting when the memory is not
    /// there, so the caller can try a smaller log.
    pub fn try_with_capacity(capacity: usize) -> Result<Self, TryReserveError> {
        let mut rows = VecDeque::new();
        rows.try_reserve_exact(capacity)?;
        Ok(Self { capacity, rows, open: None })
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The start of the oldest minute that the log still holds.
    pub fn oldest_minute_unix(&self) -> Option<u64> {
        self.rows.front().map(|row| row.minute_unix)
    }

    /// Add one BSEC step. A step in a new minute finishes the open minute.
    ///
    /// If the clock jumps back (an SNTP correction), the minutes before the
    /// jump are already stored, so the open minute is dropped if it would
    /// not be newer than the last stored row. This keeps the rows in time
    /// order, which [`Self::rows_after`] relies on.
    pub fn record(&mut self, unix: u64, values: SensorValues) {
        let minute_unix = unix - unix % 60;
        match &mut self.open {
            Some(open) if open.minute_unix == minute_unix => {
                open.last = values;
                open.gas_kohm_min = open.gas_kohm_min.min(values.gas_kohm);
            }
            _ => {
                if let Some(finished) = self.open.take() {
                    self.push(finished);
                }
                self.open = Some(OpenMinute {
                    minute_unix,
                    last: values,
                    gas_kohm_min: values.gas_kohm,
                });
            }
        }
    }

    fn push(&mut self, finished: OpenMinute) {
        let newer_than_stored = self
            .rows
            .back()
            .is_none_or(|newest| finished.minute_unix > newest.minute_unix);
        if !newer_than_stored || self.capacity == 0 {
            return;
        }
        if self.rows.len() == self.capacity {
            self.rows.pop_front();
        }
        self.rows.push_back(MinuteReading {
            minute_unix: finished.minute_unix,
            last: finished.last,
            gas_kohm_min: finished.gas_kohm_min,
        });
    }

    /// Up to `limit` finished rows that start after `after_unix`, oldest
    /// first. The web server reads the log in such small batches, so it
    /// never holds the lock while it sends over Wi-Fi.
    pub fn rows_after(&self, after_unix: u64, limit: usize) -> Vec<MinuteReading> {
        let first = self.rows.partition_point(|row| row.minute_unix <= after_unix);
        self.rows.range(first..).take(limit).copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOV_28_2026_19H: u64 = 1_795_885_200;

    fn values(gas_kohm: f32) -> SensorValues {
        SensorValues {
            static_iaq: 80.0,
            iaq_accuracy: 3,
            iaq: 85.0,
            gas_kohm,
            temp_c: 12.5,
            rh_pct: 70.0,
            pressure_hpa: 1012.0,
            bvoc_ppm: 0.8,
            co2_ppm: 600.0,
            fan_requested: false,
        }
    }

    fn log_with_capacity(capacity: usize) -> ReadingLog {
        ReadingLog::try_with_capacity(capacity).expect("a small log fits in memory")
    }

    #[test]
    fn open_minute_is_not_a_row_until_the_next_minute_starts() {
        let mut log = log_with_capacity(10);
        log.record(NOV_28_2026_19H, values(150.0));
        log.record(NOV_28_2026_19H + 57, values(140.0));
        assert!(log.is_empty());

        log.record(NOV_28_2026_19H + 60, values(130.0));
        assert_eq!(log.len(), 1);
    }

    #[test]
    fn row_keeps_last_values_and_lowest_gas_of_its_minute() {
        let mut log = log_with_capacity(10);
        log.record(NOV_28_2026_19H + 3, values(150.0));
        log.record(NOV_28_2026_19H + 21, values(40.0));
        log.record(NOV_28_2026_19H + 57, values(120.0));
        log.record(NOV_28_2026_19H + 60, values(130.0));

        assert_eq!(
            log.rows_after(0, 10),
            vec![MinuteReading {
                minute_unix: NOV_28_2026_19H,
                last: values(120.0),
                gas_kohm_min: 40.0,
            }]
        );
    }

    #[test]
    fn full_log_drops_its_oldest_row() {
        let mut log = log_with_capacity(2);
        for minute in 0..4 {
            log.record(NOV_28_2026_19H + minute * 60, values(150.0));
        }
        let minutes: Vec<u64> = log.rows_after(0, 10).iter().map(|row| row.minute_unix).collect();
        assert_eq!(minutes, vec![NOV_28_2026_19H + 60, NOV_28_2026_19H + 120]);
        assert_eq!(log.oldest_minute_unix(), Some(NOV_28_2026_19H + 60));
    }

    #[test]
    fn zero_capacity_log_stores_nothing() {
        let mut log = log_with_capacity(0);
        log.record(NOV_28_2026_19H, values(150.0));
        log.record(NOV_28_2026_19H + 60, values(150.0));
        assert!(log.is_empty());
    }

    #[test]
    fn clock_jumping_back_does_not_break_time_order() {
        let mut log = log_with_capacity(10);
        log.record(NOV_28_2026_19H + 120, values(150.0));
        log.record(NOV_28_2026_19H + 180, values(150.0));
        // SNTP moves the clock back two minutes.
        log.record(NOV_28_2026_19H + 60, values(150.0));
        log.record(NOV_28_2026_19H + 240, values(150.0));

        let minutes: Vec<u64> = log.rows_after(0, 10).iter().map(|row| row.minute_unix).collect();
        assert_eq!(minutes, vec![NOV_28_2026_19H + 120, NOV_28_2026_19H + 180]);
    }

    #[test]
    fn rows_after_returns_only_newer_rows_in_batches() {
        let mut log = log_with_capacity(10);
        for minute in 0..6 {
            log.record(NOV_28_2026_19H + minute * 60, values(150.0));
        }
        let after_first = log.rows_after(NOV_28_2026_19H, 2);
        let minutes: Vec<u64> = after_first.iter().map(|row| row.minute_unix).collect();
        assert_eq!(minutes, vec![NOV_28_2026_19H + 60, NOV_28_2026_19H + 120]);

        assert!(log.rows_after(NOV_28_2026_19H + 240, 10).is_empty());
    }

    #[test]
    fn csv_line_matches_header_columns() {
        let row = MinuteReading {
            minute_unix: NOV_28_2026_19H,
            last: SensorValues { fan_requested: true, ..values(120.0) },
            gas_kohm_min: 40.0,
        };
        let mut csv = String::new();
        row.write_csv_line(&mut csv);
        assert_eq!(
            csv,
            format!("{NOV_28_2026_19H},80.0,3,85.0,120.0,40.0,12.50,70.0,1012.0,0.80,600,1\n")
        );
        assert_eq!(
            csv.trim_end().split(',').count(),
            READINGS_CSV_HEADER.split(',').count()
        );
    }
}
