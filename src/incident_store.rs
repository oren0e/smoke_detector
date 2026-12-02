//! The last `SLOTS` incidents in flash (NVS), so they survive reboots and the
//! hours when the laptop is off.
//!
//! Each incident has its own key, `i00` to `i49`, picked by `id % SLOTS`. A
//! new incident overwrites the oldest one. One small key per incident keeps
//! each flash write small, and NVS wear-levels them. The NVS partition is
//! only 24 KB and also holds the Wi-Fi settings and the BSEC state, which is
//! why the ring is not bigger. The laptop collector keeps the full history.

use anyhow::{Context, Result};
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use fan_control::Incident;

pub const SLOTS: u32 = 50;

const NVS_NAMESPACE: &str = "incidents";

pub struct IncidentStore {
    nvs: EspNvs<NvsDefault>,
}

impl IncidentStore {
    pub fn open(partition: EspDefaultNvsPartition) -> Result<Self> {
        let nvs = EspNvs::new(partition, NVS_NAMESPACE, true)
            .context("open the incidents NVS namespace")?;
        Ok(Self { nvs })
    }

    /// Every stored incident, sorted by id, so the last one has the highest.
    /// A slot that cannot be read or decoded (for example, a record from
    /// another firmware version) is skipped, so one bad slot does not hide
    /// the others.
    pub fn load_all(&self) -> Vec<Incident> {
        let mut incidents = Vec::new();
        let mut buffer = [0u8; Incident::ENCODED_LEN];
        for slot in 0..SLOTS {
            let key = slot_key(slot);
            match self.nvs.get_blob(&key, &mut buffer) {
                Ok(None) => {}
                Ok(Some(bytes)) => match Incident::decode(bytes) {
                    Some(incident) => incidents.push(incident),
                    None => log::warn!("skipping undecodable incident in slot {key}"),
                },
                Err(e) => log::warn!("skipping unreadable incident slot {key}: {e}"),
            }
        }
        incidents.sort_by_key(|incident| incident.id);
        incidents
    }

    pub fn save(&mut self, incident: &Incident) -> Result<()> {
        let key = slot_key(incident.id % SLOTS);
        self.nvs
            .set_blob(&key, &incident.encode())
            .with_context(|| format!("write incident {} to slot {key}", incident.id))
    }
}

fn slot_key(slot: u32) -> String {
    format!("i{slot:02}")
}
