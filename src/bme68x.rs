//! BME680 / BME688 driver (forced mode), register-by-register, following
//! Bosch's BME68x reference driver (floating-point compensation).
//!
//! This is the driver from the standalone reader, changed in one way: the
//! oversampling and heater settings for each measurement now come from
//! BSEC (`ForcedConfig`) instead of fixed constants, because BSEC decides
//! how the sensor must be driven for its calibration to be valid.
//!
//! The two chips are register-compatible except for the gas measurement.
//! Every place they diverge is marked with `VARIANT DIVERGENCE`.

use anyhow::{bail, Result};
use esp_idf_svc::hal::delay::{Ets, FreeRtos, TickType};
use esp_idf_svc::hal::i2c::I2cDriver;

// ---------------------------------------------------------------------------
// Registers
// ---------------------------------------------------------------------------
const REG_CHIP_ID: u8 = 0xD0;
const REG_VARIANT_ID: u8 = 0xF0;
const REG_RESET: u8 = 0xE0;
const REG_CTRL_GAS_0: u8 = 0x70;
const REG_CTRL_GAS_1: u8 = 0x71;
const REG_CTRL_HUM: u8 = 0x72;
const REG_CTRL_MEAS: u8 = 0x74;
const REG_CONFIG: u8 = 0x75;
const REG_RES_HEAT_0: u8 = 0x5A;
const REG_GAS_WAIT_0: u8 = 0x64;
const REG_FIELD0: u8 = 0x1D; // 17 bytes of measurement data start here
const REG_COEFF1: u8 = 0x8A; // 23 bytes
const REG_COEFF2: u8 = 0xE1; // 14 bytes
const REG_COEFF3: u8 = 0x00; // 5 bytes

const CHIP_ID: u8 = 0x61; // same for BME680 and BME688
const SOFT_RESET_CMD: u8 = 0xB6;
const MODE_FORCED: u8 = 0b01;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Variant {
    Bme680, // variant_id 0x00 ("gas low")
    Bme688, // variant_id 0x01 ("gas high")
}

/// Settings for one forced-mode measurement, as requested by BSEC.
/// Oversampling uses the register encoding: 0 = skip, 1 = 1x, 2 = 2x,
/// 3 = 4x, 4 = 8x, 5 = 16x (BSEC uses the same encoding).
pub struct ForcedConfig {
    pub os_temperature: u8,
    pub os_pressure: u8,
    pub os_humidity: u8,
    pub heater_temp_c: u16,
    pub heater_ms: u16,
    pub run_gas: bool,
}

pub struct Reading {
    pub temperature_c: f32,
    pub pressure_hpa: f32,
    pub humidity_pct: f32,
    pub gas_ohm: Option<f32>, // None if the sensor flagged the gas result invalid
    pub heater_stable: bool,
}

/// Factory calibration coefficients, already converted to f32 with the
/// correct signedness.
#[derive(Default)]
struct Calib {
    t1: f32,
    t2: f32,
    t3: f32,
    p1: f32,
    p2: f32,
    p3: f32,
    p4: f32,
    p5: f32,
    p6: f32,
    p7: f32,
    p8: f32,
    p9: f32,
    p10: f32,
    h1: f32,
    h2: f32,
    h3: f32,
    h4: f32,
    h5: f32,
    h6: f32,
    h7: f32,
    gh1: f32,
    gh2: f32,
    gh3: f32,
    res_heat_val: f32,
    res_heat_range: f32,
    range_sw_err: f32, // only used by the BME680 gas formula
}

pub struct Bme68x<'d> {
    i2c: I2cDriver<'d>,
    addr: u8,
    timeout: u32,
    variant: Variant,
    calib: Calib,
    ambient_c: f32, // last measured temperature, used for the heater setpoint
}

fn le_u16(c: &[u8], lsb: usize) -> u16 {
    u16::from_le_bytes([c[lsb], c[lsb + 1]])
}

impl<'d> Bme68x<'d> {
    /// Probe 0x77 then 0x76, reset the chip, identify the variant and read
    /// the calibration data.
    pub fn new(mut i2c: I2cDriver<'d>) -> Result<Self> {
        let timeout = TickType::new_millis(50).ticks();

        let mut found = None;
        for candidate in [0x77u8, 0x76] {
            let mut id = [0u8; 1];
            if i2c
                .write_read(candidate, &[REG_CHIP_ID], &mut id, timeout)
                .is_ok()
                && id[0] == CHIP_ID
            {
                found = Some(candidate);
                break;
            }
        }
        let Some(addr) = found else {
            bail!("no BME68x found at 0x76 or 0x77");
        };

        let mut dev = Self {
            i2c,
            addr,
            timeout,
            variant: Variant::Bme680,
            calib: Calib::default(),
            ambient_c: 25.0,
        };

        dev.write_reg(REG_RESET, SOFT_RESET_CMD)?;
        FreeRtos::delay_ms(10);

        // VARIANT DIVERGENCE (1/3): identify the chip.
        // Both report chip ID 0x61; only variant_id (0xF0) tells them apart.
        let mut variant = [0u8; 1];
        dev.read(REG_VARIANT_ID, &mut variant)?;
        dev.variant = if variant[0] == 0x01 {
            Variant::Bme688
        } else {
            Variant::Bme680
        };

        dev.calib = dev.read_calib()?;

        // BSEC expects the IIR filter off (Bosch's own BSEC driver never
        // enables it), so reset it explicitly.
        dev.write_reg(REG_CONFIG, 0x00)?;
        Ok(dev)
    }

    pub fn variant(&self) -> Variant {
        self.variant
    }

    pub fn addr(&self) -> u8 {
        self.addr
    }

    fn read(&mut self, reg: u8, buf: &mut [u8]) -> Result<()> {
        self.i2c.write_read(self.addr, &[reg], buf, self.timeout)?;
        Ok(())
    }

    fn write_reg(&mut self, reg: u8, value: u8) -> Result<()> {
        self.i2c.write(self.addr, &[reg, value], self.timeout)?;
        Ok(())
    }

    fn read_calib(&mut self) -> Result<Calib> {
        let mut c = [0u8; 42];
        self.read(REG_COEFF1, &mut c[0..23])?;
        self.read(REG_COEFF2, &mut c[23..37])?;
        self.read(REG_COEFF3, &mut c[37..42])?;

        Ok(Calib {
            t1: le_u16(&c, 31) as f32,
            t2: le_u16(&c, 0) as i16 as f32,
            t3: c[2] as i8 as f32,
            p1: le_u16(&c, 4) as f32,
            p2: le_u16(&c, 6) as i16 as f32,
            p3: c[8] as i8 as f32,
            p4: le_u16(&c, 10) as i16 as f32,
            p5: le_u16(&c, 12) as i16 as f32,
            p6: c[15] as i8 as f32,
            p7: c[14] as i8 as f32,
            p8: le_u16(&c, 18) as i16 as f32,
            p9: le_u16(&c, 20) as i16 as f32,
            p10: c[22] as f32,
            // h1 and h2 share register 0xE2: h1 takes its low nibble, h2 its high nibble.
            h1: (((c[25] as u16) << 4) | (c[24] as u16 & 0x0F)) as f32,
            h2: (((c[23] as u16) << 4) | (c[24] as u16 >> 4)) as f32,
            h3: c[26] as i8 as f32,
            h4: c[27] as i8 as f32,
            h5: c[28] as i8 as f32,
            h6: c[29] as f32,
            h7: c[30] as i8 as f32,
            gh1: c[35] as i8 as f32,
            gh2: le_u16(&c, 33) as i16 as f32,
            gh3: c[36] as i8 as f32,
            res_heat_val: c[37] as i8 as f32,
            res_heat_range: ((c[39] & 0x30) >> 4) as f32,
            range_sw_err: (((c[41] & 0xF0) as i8) / 16) as f32,
        })
    }

    /// Run one forced-mode measurement with the given settings and return
    /// compensated values. Blocks until the measurement is done.
    pub fn measure_forced(&mut self, cfg: &ForcedConfig) -> Result<Reading> {
        let os_t = cfg.os_temperature.min(5);
        let os_p = cfg.os_pressure.min(5);
        let os_h = cfg.os_humidity.min(5);

        // Heater profile 0. The setpoint depends on ambient temperature,
        // so it is recomputed every time.
        if cfg.run_gas {
            let res_heat = self.res_heat_code(cfg.heater_temp_c);
            self.write_reg(REG_RES_HEAT_0, res_heat)?;
            self.write_reg(REG_GAS_WAIT_0, gas_wait_code(cfg.heater_ms))?;
            self.write_reg(REG_CTRL_GAS_0, 0x00)?; // heat_off = 0
        } else {
            self.write_reg(REG_CTRL_GAS_0, 0x08)?; // heat_off = 1
        }

        // VARIANT DIVERGENCE (2/3): the run_gas field in ctrl_gas_1 (bits 5:4).
        // BME680 enables gas measurement with 0b01, BME688 with 0b10.
        // The wrong value silently leaves gas measurement off.
        // nb_conv (bits 3:0) = 0 selects heater profile 0.
        let run_gas: u8 = match (cfg.run_gas, self.variant) {
            (false, _) => 0,
            (true, Variant::Bme680) => 0b01 << 4,
            (true, Variant::Bme688) => 0b10 << 4,
        };
        self.write_reg(REG_CTRL_GAS_1, run_gas)?;

        // ctrl_hum only takes effect on the next ctrl_meas write, which also
        // starts the measurement.
        self.write_reg(REG_CTRL_HUM, os_h)?;
        self.write_reg(REG_CTRL_MEAS, (os_t << 5) | (os_p << 2) | MODE_FORCED)?;

        // Wait for the conversion: same formula as Bosch's bme68x_get_meas_dur,
        // plus the heater time.
        const CYCLES: [u32; 6] = [0, 1, 2, 4, 8, 16];
        let cycles = CYCLES[os_t as usize] + CYCLES[os_p as usize] + CYCLES[os_h as usize];
        let tph_us = cycles * 1963 + 477 * 4 + 477 * 5 + 1000;
        let heater_ms = if cfg.run_gas { cfg.heater_ms as u32 } else { 0 };
        FreeRtos::delay_ms(tph_us / 1000 + heater_ms + 1);

        let mut status = [0u8; 1];
        for _ in 0..20 {
            self.read(REG_FIELD0, &mut status)?;
            if status[0] & 0x80 != 0 {
                break; // new_data_0 set
            }
            Ets::delay_ms(5);
        }
        if status[0] & 0x80 == 0 {
            bail!("timed out waiting for new data");
        }

        let mut b = [0u8; 17];
        self.read(REG_FIELD0, &mut b)?;

        let press_adc = ((b[2] as u32) << 12) | ((b[3] as u32) << 4) | ((b[4] as u32) >> 4);
        let temp_adc = ((b[5] as u32) << 12) | ((b[6] as u32) << 4) | ((b[7] as u32) >> 4);
        let hum_adc = ((b[8] as u32) << 8) | b[9] as u32;

        let (temperature_c, t_fine) = self.compensate_temperature(temp_adc);
        let pressure_hpa = self.compensate_pressure(press_adc, t_fine) / 100.0;
        let humidity_pct = self.compensate_humidity(hum_adc, t_fine);
        self.ambient_c = temperature_c;

        // VARIANT DIVERGENCE (3/3): where the gas result lives and how it is
        // converted to ohms.
        //   BME680: gas_r at 0x2A/0x2B (b[13], b[14]), converted with
        //           range-dependent lookup tables plus range_sw_err.
        //   BME688: gas_r at 0x2C/0x2D (b[15], b[16]), converted with a
        //           simpler closed-form formula.
        // Same bit layout in both: 10-bit ADC value, then gas_valid (bit 5),
        // heat_stab (bit 4) and gas_range (bits 3:0) in the LSB register.
        let (msb, lsb) = match self.variant {
            Variant::Bme680 => (b[13], b[14]),
            Variant::Bme688 => (b[15], b[16]),
        };
        let gas_adc = ((msb as u16) << 2) | ((lsb as u16) >> 6);
        let gas_range = (lsb & 0x0F) as usize;
        let gas_valid = cfg.run_gas && lsb & 0x20 != 0;
        let heater_stable = lsb & 0x10 != 0;

        let gas_ohm = if gas_valid {
            Some(match self.variant {
                Variant::Bme680 => self.gas_resistance_bme680(gas_adc, gas_range),
                Variant::Bme688 => gas_resistance_bme688(gas_adc, gas_range),
            })
        } else {
            None
        };

        Ok(Reading {
            temperature_c,
            pressure_hpa,
            humidity_pct,
            gas_ohm,
            heater_stable,
        })
    }

    // -----------------------------------------------------------------------
    // Compensation formulas (Bosch BME68x reference driver, float versions).
    // Temperature, pressure and humidity are identical for both variants.
    // -----------------------------------------------------------------------

    fn compensate_temperature(&self, adc: u32) -> (f32, f32) {
        let c = &self.calib;
        let a = adc as f32;
        let var1 = (a / 16384.0 - c.t1 / 1024.0) * c.t2;
        let d = a / 131072.0 - c.t1 / 8192.0;
        let var2 = d * d * (c.t3 * 16.0);
        let t_fine = var1 + var2;
        (t_fine / 5120.0, t_fine)
    }

    /// Returns pascals.
    fn compensate_pressure(&self, adc: u32, t_fine: f32) -> f32 {
        let c = &self.calib;
        let mut var1 = t_fine / 2.0 - 64000.0;
        let mut var2 = var1 * var1 * (c.p6 / 131072.0);
        var2 += var1 * c.p5 * 2.0;
        var2 = var2 / 4.0 + c.p4 * 65536.0;
        var1 = ((c.p3 * var1 * var1) / 16384.0 + c.p2 * var1) / 524288.0;
        var1 = (1.0 + var1 / 32768.0) * c.p1;
        if var1 as i32 == 0 {
            return 0.0;
        }
        let mut p = 1048576.0 - adc as f32;
        p = ((p - var2 / 4096.0) * 6250.0) / var1;
        let var1 = c.p9 * p * p / 2147483648.0;
        let var2 = p * (c.p8 / 32768.0);
        let p256 = p / 256.0;
        let var3 = p256 * p256 * p256 * (c.p10 / 131072.0);
        p + (var1 + var2 + var3 + c.p7 * 128.0) / 16.0
    }

    fn compensate_humidity(&self, adc: u32, t_fine: f32) -> f32 {
        let c = &self.calib;
        let t = t_fine / 5120.0;
        let var1 = adc as f32 - (c.h1 * 16.0 + (c.h3 / 2.0) * t);
        let var2 =
            var1 * ((c.h2 / 262144.0) * (1.0 + (c.h4 / 16384.0) * t + (c.h5 / 1048576.0) * t * t));
        let var3 = c.h6 / 16384.0;
        let var4 = c.h7 / 2097152.0;
        (var2 + (var3 + var4 * t) * var2 * var2).clamp(0.0, 100.0)
    }

    /// Heater resistance code for res_heat_0 (same for both variants).
    fn res_heat_code(&self, target_c: u16) -> u8 {
        let c = &self.calib;
        let t = target_c.min(400) as f32;
        let var1 = c.gh1 / 16.0 + 49.0;
        let var2 = (c.gh2 / 32768.0) * 0.0005 + 0.00235;
        let var3 = c.gh3 / 1024.0;
        let var4 = var1 * (1.0 + var2 * t);
        let var5 = var4 + var3 * self.ambient_c;
        let r = 3.4
            * (var5 * (4.0 / (4.0 + c.res_heat_range)) * (1.0 / (1.0 + c.res_heat_val * 0.002))
                - 25.0);
        r as u8 // float-to-int `as` saturates in Rust, so this clamps to 0..=255
    }

    /// BME680 gas resistance (part of VARIANT DIVERGENCE 3/3).
    fn gas_resistance_bme680(&self, adc: u16, range: usize) -> f32 {
        const K1: [f32; 16] = [
            0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, -0.8, 0.0, 0.0, -0.2, -0.5, 0.0, -1.0, 0.0, 0.0,
        ];
        const K2: [f32; 16] = [
            0.0, 0.0, 0.0, 0.0, 0.1, 0.7, 0.0, -0.8, -0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
        ];
        let var1 = 1340.0 + 5.0 * self.calib.range_sw_err;
        let var2 = var1 * (1.0 + K1[range] / 100.0);
        let var3 = 1.0 + K2[range] / 100.0;
        let range_f = (1u32 << range) as f32;
        1.0 / (var3 * 0.000000125 * range_f * ((adc as f32 - 512.0) / var2 + 1.0))
    }
}

/// BME688 gas resistance (part of VARIANT DIVERGENCE 3/3).
fn gas_resistance_bme688(adc: u16, range: usize) -> f32 {
    let var1 = (262144u32 >> range) as f32;
    let var2 = (4096 + (adc as i32 - 512) * 3) as f32;
    1_000_000.0 * var1 / var2
}

/// Encode a heater duration for gas_wait_0: a 6-bit value times a 4^n multiplier.
fn gas_wait_code(mut ms: u16) -> u8 {
    if ms >= 0xFC0 {
        return 0xFF;
    }
    let mut factor = 0u8;
    while ms > 0x3F {
        ms /= 4;
        factor += 1;
    }
    ms as u8 + factor * 64
}
