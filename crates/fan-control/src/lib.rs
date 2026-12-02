//! Decisions about the fan, with no ESP-IDF dependencies, so they run and
//! are tested on a PC.
//!
//! * [`AirReading`] turns one BSEC static-IAQ output into a level, or into
//!   "stabilizing" when BSEC itself does not trust the value.
//! * [`FanPolicy`] decides whether the fan should run.
//! * [`PlugSync`] decides when the plug thread must talk to the Shelly plug.
//! * [`IncidentRecorder`] turns fan-on episodes into [`Incident`] records,
//!   which have a fixed byte encoding for flash and a CSV form for the laptop.
//! * [`ReadingLog`] keeps one [`MinuteReading`] per minute for the laptop.
//! * [`SmellReports`] keeps the times a person smelled smoke, to tune the
//!   fan rule against.
//!
//! Every function takes the current time as an argument instead of reading
//! the clock, so tests can move time forward without sleeping.

mod iaq;
mod incident;
mod plug_sync;
mod policy;
mod readings;
mod smell;

pub use iaq::{AirReading, CalibratedIaq, IaqLevel};
pub use incident::{incidents_csv, Incident, IncidentRecorder, INCIDENTS_CSV_HEADER};
pub use plug_sync::{PlugSync, PlugTimings};
pub use policy::{FanPolicy, PlugState};
pub use readings::{MinuteReading, ReadingLog, SensorValues, READINGS_CSV_HEADER};
pub use smell::{SmellReports, SMELL_REPORTS_CSV_HEADER};
