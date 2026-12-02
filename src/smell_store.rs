//! The smoke-smell reports from the status page button, kept in flash (NVS)
//! so they survive reboots and the hours when the laptop is off.
//!
//! All reports are one blob under one key. A press rewrites the whole blob
//! (at most 512 bytes), which is fine for flash wear because people press
//! the button a few times a day, not every few seconds.

use anyhow::{Context, Result};
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use fan_control::SmellReports;

/// About two weeks of reports at a few a day. The laptop keeps them all.
pub const CAPACITY: usize = 64;

const NVS_NAMESPACE: &str = "smells";
const NVS_KEY_REPORTS: &str = "reports";

pub struct SmellStore {
    /// `None` when the NVS namespace could not be opened: reports are then
    /// kept in RAM only, because the button must still work.
    nvs: Option<EspNvs<NvsDefault>>,
    reports: SmellReports,
}

impl SmellStore {
    /// Opens the store and loads the saved reports. Never fails: a broken
    /// or unreadable store starts empty and logs why.
    pub fn open(partition: EspDefaultNvsPartition) -> Self {
        let nvs = EspNvs::new(partition, NVS_NAMESPACE, true)
            .inspect_err(|e| log::warn!("smell reports are not saved to flash: {e}"))
            .ok();
        let reports = nvs
            .as_ref()
            .and_then(|nvs| load(nvs).inspect_err(|e| log::warn!("{e:#}")).ok())
            .flatten()
            .unwrap_or_else(|| SmellReports::new(CAPACITY));
        log::info!("{} stored smell reports", reports.len());
        Self { nvs, reports }
    }

    pub fn reports(&self) -> &SmellReports {
        &self.reports
    }

    /// Records a report and saves all reports to flash. Returns whether the
    /// report was new (see [`SmellReports::record`]).
    pub fn record(&mut self, unix: u64) -> Result<bool> {
        if !self.reports.record(unix) {
            return Ok(false);
        }
        if let Some(nvs) = &mut self.nvs {
            nvs.set_blob(NVS_KEY_REPORTS, &self.reports.encode())
                .context("write the smell reports to flash")?;
        }
        Ok(true)
    }
}

/// `Ok(None)` when nothing is stored yet.
fn load(nvs: &EspNvs<NvsDefault>) -> Result<Option<SmellReports>> {
    let mut buffer = vec![0u8; SmellReports::new(CAPACITY).max_encoded_len()];
    let Some(bytes) = nvs
        .get_blob(NVS_KEY_REPORTS, &mut buffer)
        .context("read the smell reports from flash")?
    else {
        return Ok(None);
    };
    SmellReports::decode(CAPACITY, bytes)
        .map(Some)
        .context("decode the stored smell reports")
}
