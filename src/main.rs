//! BME688 / BME680 + Bosch BSEC2 on ESP32, with a 2.8" ILI9341 dashboard.
//!
//! Meant to run unattended on USB power:
//!   * BSEC's calibration state is saved to flash every hour, so a power cut
//!     costs at most an hour of burn-in
//!   * a fatal error restarts the chip instead of leaving it frozen
//!
//! Fan control: when static IAQ reaches "Heavily polluted" (above 200), a fan
//! plugged into a Shelly Plug S Gen3 turns on over Wi-Fi. It turns off once
//! it has run for `MIN_ON_TIME` and the air is back to "Good" (100 or below).
//! Readings with accuracy 0 never switch the fan. Build-time env vars:
//! `WIFI_SSID`, `WIFI_PASS`, `SHELLY_HOST` (the plug's fixed IP).
//!
//! Incident log: every fan-on episode is stored in flash (the last 50) and
//! shown on a web page at the address the screen shows. The laptop collector
//! `tools/collect_incidents.py` copies them from `/incidents.csv`.
//!
//! Readings log: one row of sensor values per minute, a week of them in
//! PSRAM, at `/readings.csv`. `tools/collect_readings.py` copies them to
//! the laptop. They are data for designing a better fan rule.
//!
//! Wiring
//!   BME688: SDA GPIO22, SCL GPIO33, 3V3, GND
//!   LCD:    SCK GPIO18, SDI(MOSI) GPIO23, CS GPIO5, DC GPIO21, RESET GPIO19,
//!           LED 3V3, VCC 5V (or 3V3 if jumper J1 is bridged), GND

mod bme68x;
mod bsec;
mod display;
mod incident_store;
mod smell_store;
mod network;
mod shelly;
mod web;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::delay::{Delay, FreeRtos};
use esp_idf_svc::hal::gpio::{AnyIOPin, PinDriver};
use esp_idf_svc::hal::i2c::{I2cConfig, I2cDriver};
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::hal::spi::{config::Config as SpiConfig, Dma, SpiDeviceDriver, SpiDriverConfig};
use esp_idf_svc::hal::units::FromValueType;
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs};
use mipidsi::{
    interface::SpiInterface,
    models::ILI9341Rgb565,
    options::{ColorOrder, Orientation, Rotation},
    Builder,
};

use bme68x::{Bme68x, ForcedConfig, Reading};
use bsec::{Bsec, Input, Output, Settings};
use display::Snapshot;
use fan_control::{AirReading, FanPolicy, IncidentRecorder, PlugState, ReadingLog, SensorValues};
use incident_store::IncidentStore;
use smell_store::SmellStore;
use network::NetworkLink;
use web::{SharedReadingLog, SharedWebView, WebState, WebView};

/// How much warmer the sensor runs than the room because of nearby heat
/// (ESP32, display). Only affects BSEC's compensated temperature/humidity,
/// not the air quality index. Raise it if the shown temperature reads high.
const TEMP_OFFSET_C: f32 = 0.0;

/// Save calibration at most this often (NVS wear-levels, so hourly is fine).
const STATE_SAVE_INTERVAL_NS: i64 = 3600 * 1_000_000_000;

/// The fan runs at least this long once smoke turned it on, even if the air
/// clears sooner. A short burst of smoke tends to come back.
const MIN_ON_TIME: Duration = Duration::from_secs(10 * 60);

/// Give up (and restart) after this many failed sensor reads in a row.
const MAX_CONSECUTIVE_FAILURES: u32 = 10;

/// The ESP32's clock starts at 1970 after every boot, until SNTP sets it.
/// Any time before this one (2025-01-01) means "not set yet".
const CLOCK_SET_AFTER_UNIX: u64 = 1_735_689_600;

/// A week of per-minute readings. At 48 bytes a row, that is about 480 KB,
/// which only fits in the WROVER module's PSRAM.
const READINGS_WITH_PSRAM: usize = 7 * 24 * 60;

/// Without PSRAM, keep 6 hours (about 17 KB) in internal RAM.
const READINGS_WITHOUT_PSRAM: usize = 6 * 60;

const NVS_NAMESPACE: &str = "bsec";
const NVS_KEY_STATE: &str = "state";
const NVS_KEY_CALIB_S: &str = "calib_s";

/// Unix time in seconds, or `None` while SNTP has not set the clock yet.
fn wall_clock_now() -> Option<u64> {
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    (unix >= CLOCK_SET_AFTER_UNIX).then_some(unix)
}

/// The readings log must never stop the smoke detector, so without PSRAM it
/// gets smaller, and without any memory it stays empty.
fn reserve_reading_log() -> ReadingLog {
    ReadingLog::try_with_capacity(READINGS_WITH_PSRAM)
        .or_else(|e| {
            log::warn!("no PSRAM for a week of readings ({e}), keeping {READINGS_WITHOUT_PSRAM} minutes");
            ReadingLog::try_with_capacity(READINGS_WITHOUT_PSRAM)
        })
        .unwrap_or_else(|e| {
            log::warn!("no memory for the readings log ({e}), not recording readings");
            ReadingLog::try_with_capacity(0).expect("an empty log needs no memory")
        })
}

fn sensor_values(snap: &Snapshot, fan_requested: bool) -> SensorValues {
    SensorValues {
        static_iaq: snap.siaq,
        iaq_accuracy: snap.siaq_acc,
        iaq: snap.iaq,
        gas_kohm: snap.gas_kohm,
        temp_c: snap.temp_c,
        rh_pct: snap.rh_pct,
        pressure_hpa: snap.pressure_hpa,
        bvoc_ppm: snap.bvoc_ppm,
        co2_ppm: snap.co2_ppm,
        fan_requested,
    }
}

fn now_ns() -> i64 {
    (unsafe { esp_idf_svc::sys::esp_timer_get_time() }) * 1000
}

fn main() {
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    if let Err(e) = run() {
        log::error!("fatal: {e:#}");
        FreeRtos::delay_ms(10_000);
    }
    // Only reached after a fatal error: reboot and try again.
    unsafe { esp_idf_svc::sys::esp_restart() }
}

fn run() -> Result<()> {
    let peripherals = Peripherals::take()?;

    // `take()` succeeds only once, and Wi-Fi, the incident store and the
    // BSEC state store all need the NVS partition, so take it here and clone it.
    let nvs_partition = EspDefaultNvsPartition::take().context("take the NVS partition")?;
    let sysloop = EspSystemEventLoop::take().context("take the system event loop")?;
    let mut fan_policy = FanPolicy::new(MIN_ON_TIME);

    // ---- Incident log -----------------------------------------------------------
    // The incident log must never stop the smoke detector. If flash is full
    // or broken, incidents are kept in RAM only, until the next reboot.
    let mut incident_store = IncidentStore::open(nvs_partition.clone())
        .inspect_err(|e| log::warn!("incidents are not saved to flash: {e:#}"))
        .ok();
    let stored_incidents = incident_store.as_ref().map(IncidentStore::load_all).unwrap_or_default();
    log::info!("{} stored incidents", stored_incidents.len());
    let next_incident_id = stored_incidents.last().map_or(1, |incident| incident.id + 1);
    let mut incident_recorder = IncidentRecorder::new(next_incident_id);
    let web_view: SharedWebView = Arc::new(Mutex::new(WebView {
        snapshot: Snapshot::empty(),
        open_incident: None,
        incidents: stored_incidents.into(),
    }));

    let reading_log: SharedReadingLog = Arc::new(Mutex::new(reserve_reading_log()));

    let network = NetworkLink::spawn(
        peripherals.modem,
        sysloop,
        nvs_partition.clone(),
        WebState {
            view: Arc::clone(&web_view),
            readings: Arc::clone(&reading_log),
            smells: SmellStore::open(nvs_partition.clone()),
        },
    )
    .context("start the network thread")?;

    // ---- LCD (SPI2) --------------------------------------------------------
    let spi = SpiDeviceDriver::new_single(
        peripherals.spi2,
        peripherals.pins.gpio18,      // SCK  -> LCD SCK
        peripherals.pins.gpio23,      // MOSI -> LCD SDI(MOSI)
        None::<AnyIOPin>,             // no MISO: the display is write-only
        Some(peripherals.pins.gpio5), // CS   -> LCD CS
        &SpiDriverConfig::new().dma(Dma::Auto(4096)),
        &SpiConfig::new().baudrate(20.MHz().into()),
    )?;
    let dc = PinDriver::output(peripherals.pins.gpio21)?; // LCD DC/RS
    let rst = PinDriver::output(peripherals.pins.gpio19)?; // LCD RESET

    // mipidsi batches pixel data into this buffer before each SPI write.
    let buffer: &'static mut [u8] = Box::leak(vec![0u8; 1024].into_boxed_slice());
    let mut delay = Delay::new_default();

    let mut lcd = Builder::new(ILI9341Rgb565, SpiInterface::new(spi, dc, buffer))
        .reset_pin(rst)
        .orientation(Orientation::new().rotate(Rotation::Deg90).flip_horizontal()) // landscape
        // Most of these modules are wired BGR. If red and blue look swapped,
        // change to ColorOrder::Rgb. If the text is mirrored, add
        // .flip_horizontal() after .rotate(...).
        .color_order(ColorOrder::Bgr)
        .init(&mut delay)
        .map_err(|e| anyhow!("LCD init failed: {e:?}"))?;

    let mut snap = Snapshot::empty();
    display::draw_frame(&mut lcd).map_err(|e| anyhow!("LCD draw failed: {e:?}"))?;
    display::draw_values(&mut lcd, &snap).map_err(|e| anyhow!("LCD draw failed: {e:?}"))?;

    // ---- Sensor (I2C) --------------------------------------------------------
    let i2c_config = I2cConfig::new()
        .baudrate(100.kHz().into())
        .sda_enable_pullup(true)
        .scl_enable_pullup(true);
    let i2c = I2cDriver::new(
        peripherals.i2c0,
        peripherals.pins.gpio22, // SDA
        peripherals.pins.gpio33, // SCL
        &i2c_config,
    )?;
    let mut sensor = Bme68x::new(i2c)?;
    log::info!("Found {:?} at 0x{:02X}", sensor.variant(), sensor.addr());

    // ---- BSEC + saved calibration state ----------------------------------------
    let nvs = EspNvs::new(nvs_partition, NVS_NAMESPACE, true)?;
    let mut buf = vec![0u8; bsec::MAX_STATE_BLOB_SIZE];
    let saved_state = nvs.get_blob(NVS_KEY_STATE, &mut buf)?.map(|s| s.to_vec());
    let calib_base_s = match &saved_state {
        Some(s) => {
            log::info!("Restoring saved BSEC state ({} bytes)", s.len());
            nvs.get_u64(NVS_KEY_CALIB_S)?.unwrap_or(0)
        }
        None => {
            log::info!("No saved BSEC state, calibrating from scratch");
            0
        }
    };

    let mut bsec = Bsec::new(
        bsec::config_blob(),
        saved_state.as_deref(),
        &bsec::SUBSCRIBED_OUTPUTS,
        bsec::SAMPLE_RATE_LP,
    )?;
    let (a, b, c, d) = bsec.version;
    log::info!("BSEC {a}.{b}.{c}.{d} running");

    let mut last_save_ns: Option<i64> = None;
    let mut failures = 0u32;
    let mut logged_first_settings = false;

    loop {
        let t = now_ns();
        let settings = bsec.sensor_control(t)?;

        if settings.trigger_measurement && settings.op_mode != bsec::OP_MODE_SLEEP {
            // Oversampling 0 means "skip": the chip then returns a fixed ADC
            // value, and the compensated reading only follows temperature.
            // Log BSEC's choice once so a skipped channel is visible.
            if !logged_first_settings {
                logged_first_settings = true;
                log::info!(
                    "BSEC settings: os_t={} os_p={} os_h={} heater={}C/{}ms, wants pressure={}",
                    settings.os_temperature,
                    settings.os_pressure,
                    settings.os_humidity,
                    settings.heater_temp_c,
                    settings.heater_ms,
                    settings.wants(bsec::IN_PRESSURE)
                );
            }

            if settings.op_mode != bsec::OP_MODE_FORCED {
                bail!(
                    "BSEC requested op_mode {} (parallel); this firmware only supports forced \
                     mode. Use a 3s low-power config such as bme688_sel_33v_3s_28d.",
                    settings.op_mode
                );
            }

            let cfg = ForcedConfig {
                os_temperature: settings.os_temperature,
                os_pressure: settings.os_pressure,
                os_humidity: settings.os_humidity,
                heater_temp_c: settings.heater_temp_c,
                heater_ms: settings.heater_ms,
                run_gas: settings.run_gas,
            };

            match sensor.measure_forced(&cfg) {
                Ok(reading) => {
                    failures = 0;
                    snap.sensor_errors = 0;
                    snap.pressure_hpa = reading.pressure_hpa;
                    snap.calib_s = calib_base_s + (t / 1_000_000_000) as u64;

                    if !reading.heater_stable && settings.run_gas {
                        log::debug!("heater not stable this cycle");
                    }

                    // Like Bosch's driver, skip the step if BSEC wanted gas
                    // and the gas result is invalid.
                    if settings.run_gas && reading.gas_ohm.is_none() {
                        log::warn!("gas reading invalid, skipping this BSEC step");
                    } else {
                        let inputs = build_inputs(t, &settings, &reading);
                        let outputs = bsec.do_steps(&inputs)?;
                        apply(&mut snap, &outputs);
                        log_line(&snap, &outputs);

                        let reading = AirReading::from_bsec(snap.siaq, snap.siaq_acc);
                        let now = Instant::now();
                        if let Some(change) = fan_policy.on_reading(reading, now) {
                            log::info!("fan: {change:?} at static IAQ {:.1}", snap.siaq);
                        }
                        let desired = fan_policy.desired_plug_state();
                        if let Some(finished) =
                            incident_recorder.on_step(desired, reading, now, wall_clock_now())
                        {
                            log::info!(
                                "incident {} ended: fan ran {} s, peak static IAQ {:.1}",
                                finished.id,
                                finished.fan_on_secs,
                                finished.peak_static_iaq
                            );
                            if let Some(Err(e)) = incident_store.as_mut().map(|store| store.save(&finished)) {
                                log::warn!("could not store incident: {e:#}");
                            }
                            let mut view = web::lock(&web_view);
                            view.incidents.push_back(finished);
                            while view.incidents.len() > incident_store::SLOTS as usize {
                                view.incidents.pop_front();
                            }
                        }
                        if let Some(unix) = wall_clock_now() {
                            let fan_requested = desired == PlugState::On;
                            web::lock(&reading_log).record(unix, sensor_values(&snap, fan_requested));
                        }
                    }

                    // Save calibration hourly, once BSEC has some confidence.
                    let due = last_save_ns.map_or(true, |last| t - last >= STATE_SAVE_INTERVAL_NS);
                    // A failed save is retried at the next interval. It must not
                    // restart the chip, because a full flash would then make it
                    // restart forever.
                    if snap.siaq_acc >= 1 && due {
                        last_save_ns = Some(t);
                        let saved = bsec.get_state().and_then(|state| {
                            nvs.set_blob(NVS_KEY_STATE, &state).context("write the BSEC state")?;
                            nvs.set_u64(NVS_KEY_CALIB_S, snap.calib_s)
                                .context("write the calibration time")?;
                            Ok(state.len())
                        });
                        match saved {
                            Ok(len) => log::info!("Saved BSEC state ({len} bytes)"),
                            Err(e) => log::warn!("could not save BSEC state: {e:#}"),
                        }
                    }
                }
                Err(e) => {
                    failures += 1;
                    snap.sensor_errors = failures;
                    log::warn!("measurement failed ({failures}): {e}");
                    if failures >= MAX_CONSECUTIVE_FAILURES {
                        bail!("sensor failed {failures} times in a row");
                    }
                }
            }

            network.request_plug_state(fan_policy.desired_plug_state());
            snap.fan_requested = fan_policy.desired_plug_state() == PlugState::On;
            snap.plug_link_up = network.is_plug_link_up();
            snap.ip_address = network.ip_address();
            {
                let mut view = web::lock(&web_view);
                view.snapshot = snap.clone();
                view.open_incident = incident_recorder.open_incident(Instant::now());
            }

            // A display glitch must never stop the measurements, so just log it.
            if let Err(e) = display::draw_values(&mut lcd, &snap) {
                log::warn!("LCD draw failed: {e:?}");
            }
        }

        // BSEC is strict about timing: sleep until exactly when it asked.
        let wait_ms = (settings.next_call_ns - now_ns()) / 1_000_000;
        if wait_ms > 0 {
            FreeRtos::delay_ms(wait_ms as u32);
        }
    }
}

/// Hand BSEC exactly the inputs it asked for in `process_data`, the same way
/// Bosch's bsec2.cpp does (pressure in hPa, profile part 0 in forced mode).
fn build_inputs(t: i64, s: &Settings, r: &Reading) -> Vec<Input> {
    let mut v = Vec::with_capacity(6);
    if s.wants(bsec::IN_HEATSOURCE) {
        v.push(Input::new(t, bsec::IN_HEATSOURCE, TEMP_OFFSET_C));
    }
    if s.wants(bsec::IN_TEMPERATURE) {
        v.push(Input::new(t, bsec::IN_TEMPERATURE, r.temperature_c));
    }
    if s.wants(bsec::IN_HUMIDITY) {
        v.push(Input::new(t, bsec::IN_HUMIDITY, r.humidity_pct));
    }
    if s.wants(bsec::IN_PRESSURE) {
        // BSEC takes pressure in pascals (bsec_datatypes.h), not hPa.
        const PA_PER_HPA: f32 = 100.0;
        v.push(Input::new(t, bsec::IN_PRESSURE, r.pressure_hpa * PA_PER_HPA));
    }
    if let Some(gas) = r.gas_ohm {
        if s.wants(bsec::IN_GASRESISTOR) {
            v.push(Input::new(t, bsec::IN_GASRESISTOR, gas));
        }
        if s.wants(bsec::IN_PROFILE_PART) {
            v.push(Input::new(t, bsec::IN_PROFILE_PART, 0.0));
        }
    }
    v
}

/// Copy the fresh BSEC outputs into the snapshot. Values BSEC didn't update
/// on this step keep their previous reading.
fn apply(snap: &mut Snapshot, outputs: &[Output]) {
    for o in outputs {
        match o.id {
            bsec::OUT_STATIC_IAQ => {
                snap.siaq = o.signal;
                snap.siaq_acc = o.accuracy;
            }
            bsec::OUT_IAQ => snap.iaq = o.signal,
            bsec::OUT_BREATH_VOC_EQUIVALENT => snap.bvoc_ppm = o.signal,
            bsec::OUT_CO2_EQUIVALENT => snap.co2_ppm = o.signal,
            bsec::OUT_COMP_TEMPERATURE => snap.temp_c = o.signal,
            bsec::OUT_COMP_HUMIDITY => snap.rh_pct = o.signal,
            bsec::OUT_RAW_GAS => snap.gas_kohm = o.signal / 1000.0,
            _ => {}
        }
    }
}

fn log_line(s: &Snapshot, outputs: &[Output]) {
    let find = |id| outputs.iter().find(|o| o.id == id).map(|o| o.signal);
    let stab = find(bsec::OUT_STABILIZATION_STATUS).map_or(false, |v| v > 0.5);
    let run_in = find(bsec::OUT_RUN_IN_STATUS).map_or(false, |v| v > 0.5);
    println!(
        "sIAQ {:5.1} (acc {}) | IAQ {:5.1} | bVOC {:5.2} ppm | CO2eq {:5.0} ppm | T {:5.2} C | RH {:4.1} % | P {:7.2} hPa | gas {:7.1} kOhm | stab {} run-in {} | calib {}h{:02}m",
        s.siaq, s.siaq_acc, s.iaq, s.bvoc_ppm, s.co2_ppm, s.temp_c, s.rh_pct, s.pressure_hpa,
        s.gas_kohm, stab as u8, run_in as u8, s.calib_s / 3600, (s.calib_s % 3600) / 60
    );
}
