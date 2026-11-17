//! BME688 / BME680 + Bosch BSEC2 on ESP32, with a 2.8" ILI9341 dashboard.
//!
//! Meant to run unattended on USB power:
//!   * BSEC's calibration state is saved to flash every hour, so a power cut
//!     costs at most an hour of burn-in
//!   * a fatal error restarts the chip instead of leaving it frozen
//!
//! Wiring
//!   BME688: SDA GPIO22, SCL GPIO33, 3V3, GND
//!   LCD:    SCK GPIO18, SDI(MOSI) GPIO23, CS GPIO5, DC GPIO21, RESET GPIO19,
//!           LED 3V3, VCC 5V (or 3V3 if jumper J1 is bridged), GND

mod bme68x;
mod bsec;
mod display;

use anyhow::{anyhow, bail, Result};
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

/// How much warmer the sensor runs than the room because of nearby heat
/// (ESP32, display). Only affects BSEC's compensated temperature/humidity,
/// not the air quality index. Raise it if the shown temperature reads high.
const TEMP_OFFSET_C: f32 = 0.0;

/// Save calibration at most this often (NVS wear-levels, so hourly is fine).
const STATE_SAVE_INTERVAL_NS: i64 = 3600 * 1_000_000_000;

/// Give up (and restart) after this many failed sensor reads in a row.
const MAX_CONSECUTIVE_FAILURES: u32 = 10;

const NVS_NAMESPACE: &str = "bsec";
const NVS_KEY_STATE: &str = "state";
const NVS_KEY_CALIB_S: &str = "calib_s";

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
    let nvs = EspNvs::new(EspDefaultNvsPartition::take()?, NVS_NAMESPACE, true)?;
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

    loop {
        let t = now_ns();
        let settings = bsec.sensor_control(t)?;

        if settings.trigger_measurement && settings.op_mode != bsec::OP_MODE_SLEEP {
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
                    }

                    // Save calibration hourly, once BSEC has some confidence.
                    let due = last_save_ns.map_or(true, |last| t - last >= STATE_SAVE_INTERVAL_NS);
                    if snap.siaq_acc >= 1 && due {
                        match bsec.get_state() {
                            Ok(state) => {
                                nvs.set_blob(NVS_KEY_STATE, &state)?;
                                nvs.set_u64(NVS_KEY_CALIB_S, snap.calib_s)?;
                                last_save_ns = Some(t);
                                log::info!("Saved BSEC state ({} bytes)", state.len());
                            }
                            Err(e) => log::warn!("could not read BSEC state: {e}"),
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
        v.push(Input::new(t, bsec::IN_PRESSURE, r.pressure_hpa));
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
            _ => {}
        }
    }
}

fn log_line(s: &Snapshot, outputs: &[Output]) {
    let find = |id| outputs.iter().find(|o| o.id == id).map(|o| o.signal);
    let gas_k = find(bsec::OUT_RAW_GAS).map_or(f32::NAN, |g| g / 1000.0);
    let stab = find(bsec::OUT_STABILIZATION_STATUS).map_or(false, |v| v > 0.5);
    let run_in = find(bsec::OUT_RUN_IN_STATUS).map_or(false, |v| v > 0.5);
    println!(
        "sIAQ {:5.1} (acc {}) | IAQ {:5.1} | bVOC {:5.2} ppm | CO2eq {:5.0} ppm | T {:5.2} C | RH {:4.1} % | P {:7.2} hPa | gas {:7.1} kOhm | stab {} run-in {} | calib {}h{:02}m",
        s.siaq, s.siaq_acc, s.iaq, s.bvoc_ppm, s.co2_ppm, s.temp_c, s.rh_pct, s.pressure_hpa,
        gas_k, stab as u8, run_in as u8, s.calib_s / 3600, (s.calib_s % 3600) / 60
    );
}
